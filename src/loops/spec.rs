//! The spec agent: the specification pass.
//!
//! Holds no long-lived session. Every handoff runs one fresh pass in a fresh
//! transcript, so nothing from an earlier pass is carried over; the transcript
//! is thrown away once the specification has been handed to the tickets agent.

use crate::Config;
use crate::api::Message;
use crate::plan_document::Plan;
use crate::prompts;
use crate::specification::Specification;
use crate::tools::{Phase, Source};

use super::FailureKind;
use super::InvocationContext;
use super::agent::{self, Stop};

/// Why one `to_spec` returned.
// The specification payload is large, but it is moved straight to the caller:
// boxing it would only change the type the spec fixes here.
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    /// The spec agent called `finish_spec`: carries the specification object it
    /// wrote in that call, and nothing else from the pass.
    Handoff(Specification),
    /// The model ended its turn without calling `finish_spec`. It may be done,
    /// or it may be waiting for the user -- the API cannot tell the two apart.
    TurnEnd,
    /// The loop broke off on an error or the step limit; the detail is already
    /// on screen.
    Failed(FailureKind),
}

/// Turn the plan object into a technical specification and hand it over. One
/// fresh transcript per call: nothing from an earlier pass is carried over. The
/// plan is rendered to markdown here and nowhere else on this side of the
/// boundary, so the spec agent receives exactly the document the plan agent's
/// object describes.
pub fn to_spec(config: &Config, scope: &str, plan: &Plan) -> Outcome {
    to_spec_in(config, scope, plan, InvocationContext::default())
}

/// The same fresh specification pass with an explicit invocation context.
pub(crate) fn to_spec_in(
    config: &Config,
    scope: &str,
    plan: &Plan,
    invocation: InvocationContext<'_>,
) -> Outcome {
    let mut messages = vec![
        Message::system(format!(
            "{}{}{}",
            prompts::SPEC_SYSTEM_PROMPT,
            scope,
            prompts::decision_guidance(Phase::Spec, config.has_jeff())
        )),
        Message::user(format!(
            "{}{}",
            prompts::SPEC_KICKOFF_PROMPT,
            plan.to_markdown()
        )),
    ];

    match agent::run_agent_loop_with_context(
        &mut messages,
        config,
        Phase::Spec,
        Source::Plan(plan),
        invocation,
    ) {
        Stop::Spec(spec) => Outcome::Handoff(spec),
        Stop::TurnEnd => Outcome::TurnEnd,
        Stop::Failed(kind) => Outcome::Failed(kind),
        // The spec agent offers none of the others: only the plan and tickets
        // agents hand off, only the code agent completes, and the summary pass
        // is the summary agent's alone.
        Stop::Summary(_) => unreachable!("the spec agent offers no summary pass"),
        Stop::Handoff(_) => unreachable!("the spec agent offers no plan handoff"),
        Stop::Tickets(_) => unreachable!("the spec agent offers no ticket handoff"),
        Stop::Review(_) => unreachable!("the spec agent offers no review handoff"),
        Stop::Triage(_) => unreachable!("the spec agent offers no triage handoff"),
        Stop::Complete => unreachable!("the spec agent offers no completion"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CallError, Outgoing, RawResponse, Transport};
    use crate::loops::test_support::JEFF_GUIDANCE;
    use crate::plan_document::Plan;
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
                "the spec pass made an unexpected extra request"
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

    fn plan() -> Plan {
        Plan {
            goal: "Append startup guidance".to_string(),
            decisions: Vec::new(),
            defaults: Vec::new(),
            constraints: Vec::new(),
            open_questions: Vec::new(),
        }
    }

    /// The first system message the spec pass sends is the unchanged spec
    /// prompt, then the scope, then the spec phase's guidance, in that order.
    #[test]
    fn when_session_started_given_jeff_configured_then_first_message_is_prompt_scope_and_guidance_in_order()
     {
        let script = Script::new(vec![answer("ready for the spec")]);
        let config = config(script.clone()).with_jeff(
            "http://jeff.test/v1/chat/completions",
            "jeff-model",
            Some("jeff-key".to_string()),
        );
        let scope = "# the approved spec scope";

        assert!(matches!(to_spec(&config, scope, &plan()), Outcome::TurnEnd));

        let requests = script.requests();
        assert_eq!(requests.len(), 1, "the spec pass sent one request");
        let first = requests[0]["messages"][0]["content"]
            .as_str()
            .expect("the first request carries a system message");
        assert_eq!(
            first,
            format!("{}{}{}", prompts::SPEC_SYSTEM_PROMPT, scope, JEFF_GUIDANCE),
            "the spec system prompt, scope and spec guidance keep their order"
        );
    }

    /// Empty/zero/nil boundary: without Jeff configured the appended guidance is
    /// empty, so the first system message is exactly the prompt followed by the
    /// scope, byte for byte.
    #[test]
    fn when_session_started_given_jeff_not_configured_then_first_message_is_byte_identical_to_before()
     {
        let script = Script::new(vec![answer("ready for the spec")]);
        let config = config(script.clone());
        let scope = "# the approved spec scope";

        assert!(matches!(to_spec(&config, scope, &plan()), Outcome::TurnEnd));

        let requests = script.requests();
        let first = requests[0]["messages"][0]["content"]
            .as_str()
            .expect("the first request carries a system message");
        assert_eq!(
            first,
            format!("{}{}", prompts::SPEC_SYSTEM_PROMPT, scope),
            "no guidance is appended while Jeff is not configured"
        );
        assert!(
            !first.contains("tools.decide"),
            "the disabled first message carries no decision guidance"
        );
    }
}
