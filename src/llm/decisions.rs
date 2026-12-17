//! The OpenAI Decisions wire format: POST /v1/decisions.
//!
//! A caller asks several independent questions about one piece of state in a
//! single request. prepare_decisions builds that request: the question slice is
//! encoded per kind into the wire's questions array, the state is carried as a
//! JSON *string* in input, and the settings contribute the URL, the model and
//! the authentication. Everything here is pure -- no transport, no clock, no
//! environment, no filesystem -- so the module is exercised against literal
//! JSON with no fixture and no key.

use crate::api::{CallError, Outgoing, RawResponse, TokenUsage, Transport};
use crate::llm::factory::ProviderSettings;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The fewest questions a batch is worth sending: below this, answering them as
/// one batch costs more than asking them singly.
pub const MIN_DECIDE_BATCH_ITEMS: usize = 8;

/// The most questions one batch request may carry. This module exports the
/// bound only; it does not enforce it.
pub const MAX_DECIDE_BATCH_ITEMS: usize = 64;

/// The most workers one batch decision may run at once. This bounds how many
/// requests a single batch keeps in flight; the batch size itself is unbounded.
pub const DECISION_WORKER_LIMIT: usize = 8;

/// One question in a decisions batch, in the shape the caller speaks.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionQuestion {
    Bool {
        name: String,
        instructions: String,
        true_criteria: String,
        false_criteria: String,
    },
    Choice {
        name: String,
        instructions: String,
        choices: Vec<(String, String)>,
    },
    Score {
        name: String,
        instructions: String,
        criteria: Vec<String>,
    },
}

/// One answer to one question, keyed in a response by the name it was asked
/// under.
#[derive(Debug, Clone, PartialEq)]
pub enum DecisionAnswer {
    Bool {
        probability: f64,
    },
    Choice {
        choice: String,
        confidence: f64,
        probabilities: BTreeMap<String, f64>,
    },
    Score {
        score: f64,
        confidence: f64,
    },
}

/// A decoded decisions response: one answer per asked question plus the
/// provider-reported usage of the call.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResponse {
    pub answers: BTreeMap<String, DecisionAnswer>,
    pub usage: TokenUsage,
}

/// The batch decision seam: one call answers a whole batch of questions about
/// the matching state values.
///
/// The runner is the only piece a deployment supplies, so everything above it
/// -- the agent loop, the script tool, the diagnostic triage -- speaks to a
/// runner through a `DecisionHandle` without knowing the transport.
pub trait DecisionRunner: Send + Sync {
    /// Decide every question about its state value, one result per item.
    fn decide_batch(
        &self,
        states: &[Value],
        questions: &[DecisionQuestion],
    ) -> Vec<Result<DecisionResponse, String>>;
}

/// A cloneable, pointer-equal handle to one decision runner.
///
/// Cloning shares the same runner rather than duplicating it, which is what
/// makes two handles built from the same runner compare equal while a handle
/// built from a different runner does not. The debug representation is fixed
/// so it never demands that the runner be debug-formattable.
#[derive(Clone)]
pub struct DecisionHandle {
    runner: Arc<dyn DecisionRunner>,
}

impl DecisionHandle {
    /// Wrap one runner, taking shared ownership of it.
    pub fn new(runner: Arc<dyn DecisionRunner>) -> DecisionHandle {
        DecisionHandle { runner }
    }

    /// Decide the batch, forwarding both slices unchanged and returning the
    /// runner's results as they came back.
    pub fn decide_batch(
        &self,
        states: &[Value],
        questions: &[DecisionQuestion],
    ) -> Vec<Result<DecisionResponse, String>> {
        self.runner.decide_batch(states, questions)
    }
}

impl std::fmt::Debug for DecisionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DecisionHandle")
    }
}

impl PartialEq for DecisionHandle {
    fn eq(&self, other: &DecisionHandle) -> bool {
        Arc::ptr_eq(&self.runner, &other.runner)
    }
}

impl Eq for DecisionHandle {}

/// The production batch runner: one decisions request per state value over a
/// shared transport, decided by a bounded pool of scoped worker threads.
///
/// The runner owns only the request coordinates and a shared transport, so
/// cloning is never needed: one runner decides every batch a caller hands it,
/// and the transport is the single place a network would be touched.
pub struct ParallelDecisionRunner {
    settings: ProviderSettings,
    transport: Arc<dyn Transport>,
}

impl ParallelDecisionRunner {
    /// Build a runner from the provider coordinates and the shared transport.
    pub fn new(
        settings: ProviderSettings,
        transport: Arc<dyn Transport>,
    ) -> ParallelDecisionRunner {
        ParallelDecisionRunner {
            settings,
            transport,
        }
    }

    /// Decide one state value: build its request, send it once, and decode the
    /// single response. Any failure becomes the plain display form the caller
    /// sees for that item alone.
    fn decide_one(
        &self,
        state: &Value,
        questions: &[DecisionQuestion],
    ) -> Result<DecisionResponse, String> {
        let outgoing = prepare_decisions(&self.settings, state, questions);
        match self.transport.send(&outgoing) {
            Ok(raw) => decode_decisions(raw, questions).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        }
    }
}

impl DecisionRunner for ParallelDecisionRunner {
    /// Decide every state value and return one result per item in input order.
    ///
    /// The batch is decided by at most the exported worker limit of workers,
    /// each taking every n-th item; results are collected under their item
    /// index so completion order never changes the returned order. No item is
    /// ever retried, queued or timed out here.
    fn decide_batch(
        &self,
        states: &[Value],
        questions: &[DecisionQuestion],
    ) -> Vec<Result<DecisionResponse, String>> {
        let workers = DECISION_WORKER_LIMIT.min(states.len());
        if workers == 0 {
            return Vec::new();
        }

        let mut decided: Vec<(usize, Result<DecisionResponse, String>)> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|worker| {
                        scope.spawn(move || {
                            (worker..states.len())
                                .step_by(workers)
                                .map(|index| (index, self.decide_one(&states[index], questions)))
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|handle| handle.join().unwrap_or_default())
                    .collect()
            });

        // Each item carries its input index, so completion order is forgotten
        // here and the caller sees exactly the order it asked in.
        decided.sort_by_key(|(index, _)| *index);
        decided.into_iter().map(|(_, result)| result).collect()
    }
}

/// Build the decisions request for the questions about the state.
///
/// The body carries exactly model, input and questions: the state is serialised
/// to a JSON string (the literal "null" when the serializer refuses it), and the
/// questions keep their input order. Nothing here validates the batch size; a
/// caller decides what to send.
pub fn prepare_decisions(
    settings: &ProviderSettings,
    state: &Value,
    questions: &[DecisionQuestion],
) -> Outgoing {
    let questions: Vec<Value> = questions.iter().map(encode_question).collect();
    let mut body = serde_json::Map::new();
    body.insert("model".to_string(), Value::String(settings.model.clone()));
    body.insert("input".to_string(), Value::String(encoded_state(state)));
    body.insert("questions".to_string(), Value::Array(questions));

    Outgoing {
        url: settings.url.clone(),
        auth: settings.auth(),
        body: Value::Object(body),
    }
}

/// The state as the wire carries it: the JSON text of the value. A serializer
/// that refuses the value degrades to the literal "null" rather than failing the
/// preparation.
fn encoded_state(state: &Value) -> String {
    serde_json::to_string(state).unwrap_or_else(|_| "null".to_string())
}

/// Encode one question into its wire object, per kind.
fn encode_question(question: &DecisionQuestion) -> Value {
    let object = match question {
        DecisionQuestion::Bool {
            name,
            instructions,
            true_criteria,
            false_criteria,
        } => bool_question(name, instructions, true_criteria, false_criteria),
        DecisionQuestion::Choice {
            name,
            instructions,
            choices,
        } => choice_question(name, instructions, choices),
        DecisionQuestion::Score {
            name,
            instructions,
            criteria,
        } => score_question(name, instructions, criteria),
    };
    Value::Object(object)
}

/// The three fields every question kind carries, with the wire's kind name.
fn base_question(name: &str, kind: &str, instructions: &str) -> serde_json::Map<String, Value> {
    let mut object = serde_json::Map::new();
    object.insert("name".to_string(), Value::String(name.to_string()));
    object.insert("type".to_string(), Value::String(kind.to_string()));
    object.insert(
        "instructions".to_string(),
        Value::String(instructions.to_string()),
    );
    object
}

/// A predicate question: the criteria are folded into the instructions, one
/// blank line before the true line and a single newline before the false line.
fn bool_question(
    name: &str,
    instructions: &str,
    true_criteria: &str,
    false_criteria: &str,
) -> serde_json::Map<String, Value> {
    let combined =
        format!("{instructions}\n\nTrue means: {true_criteria}\nFalse means: {false_criteria}");
    base_question(name, "predicate", &combined)
}

/// A choice question: each choice becomes an object of its value and its
/// description, in input order.
fn choice_question(
    name: &str,
    instructions: &str,
    choices: &[(String, String)],
) -> serde_json::Map<String, Value> {
    let mut object = base_question(name, "choice", instructions);
    let choices: Vec<Value> = choices
        .iter()
        .map(|(value, description)| {
            let mut entry = serde_json::Map::new();
            entry.insert("value".to_string(), Value::String(value.clone()));
            entry.insert(
                "description".to_string(),
                Value::String(description.clone()),
            );
            Value::Object(entry)
        })
        .collect();
    object.insert("choices".to_string(), Value::Array(choices));
    object
}

/// A score question: each criterion becomes one level labelled by it, in index
/// order.
fn score_question(
    name: &str,
    instructions: &str,
    criteria: &[String],
) -> serde_json::Map<String, Value> {
    let mut object = base_question(name, "score", instructions);
    let levels: Vec<Value> = criteria
        .iter()
        .map(|criterion| {
            let mut entry = serde_json::Map::new();
            entry.insert("label".to_string(), Value::String(criterion.clone()));
            Value::Object(entry)
        })
        .collect();
    object.insert("levels".to_string(), Value::Array(levels));
    object
}

/// Decode a decisions response against the questions that were asked.
///
/// Only the asked questions are decoded, keyed by their names; an answer the
/// caller did not ask for is ignored. The usage object is tolerant: only a
/// non-negative integer `input_tokens` contributes, and every other counter
/// stays zero.
///
/// Failures are reported in a fixed precedence, from the least to the most
/// specific reading of the body: a body that is not JSON, or is JSON but not an
/// object, is a transport error on any status; a nested `error` object and a
/// non-2xx status are API errors carrying the raw status, whatever the body
/// otherwise holds; a top-level `type` of `"refusal"` is a malformed response;
/// and a missing or mismatched answer set is malformed too. No partial answer
/// set is ever returned.
pub fn decode_decisions(
    raw: RawResponse,
    questions: &[DecisionQuestion],
) -> Result<DecisionResponse, CallError> {
    let status = raw.status;

    // Parse to a value first: a body that is not JSON, or is JSON but not an
    // object, is an invalid response on any status. Only a JSON object can
    // carry the nested error or the answers the caller asked for, so this
    // check precedes the status check.
    let body: Value =
        serde_json::from_str(&raw.body).map_err(|error| invalid_response(status, &error))?;
    let Some(object) = body.as_object() else {
        let error: serde_json::Error =
            serde::de::Error::custom("invalid type: expected a JSON object");
        return Err(invalid_response(status, &error));
    };

    // A provider error object is an API failure whatever the status says: a
    // 2xx body carrying one is still the provider refusing to answer.
    if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
        return Err(CallError::Api {
            status,
            message: api_error_message(error, &raw.body),
        });
    }

    // A status outside 2xx is the provider's own verdict, so its raw body is
    // the message: there is no answer set to decode.
    if !(200..300).contains(&status) {
        return Err(CallError::Api {
            status,
            message: raw.body.clone(),
        });
    }

    // A refusal is a well-formed answer to a question the model declined to
    // answer, so it is reported as malformed rather than as an API failure.
    if is_refusal(object) {
        return Err(CallError::Malformed(
            "the decisions response is a refusal rather than answers".to_string(),
        ));
    }

    let answers = object.get("answers").and_then(Value::as_array);

    let mut decoded = BTreeMap::new();
    for question in questions {
        let name = question_name(question);
        let answer = answers
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .find(|answer| answer.get("name").and_then(Value::as_str) == Some(name))
            .ok_or_else(|| {
                CallError::Malformed(format!("the response carried no answer for `{name}`"))
            })?;
        decoded.insert(name.to_string(), decode_answer(question, name, answer)?);
    }

    Ok(DecisionResponse {
        answers: decoded,
        usage: decode_usage(object.get("usage")),
    })
}

/// The invalid-response shape, matching the other providers' wording.
fn invalid_response(status: i32, error: &serde_json::Error) -> CallError {
    CallError::Transport(format!(
        "invalid JSON response (HTTP {}): {}",
        status, error
    ))
}

/// The message an API failure carries: the provider's own nested string
/// message when there is one, the raw body otherwise.
fn api_error_message(error: &Value, raw_body: &str) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(raw_body)
        .to_string()
}

/// Whether the body declares itself a refusal of the whole batch.
fn is_refusal(object: &serde_json::Map<String, Value>) -> bool {
    object.get("type").and_then(Value::as_str) == Some("refusal")
}

/// The name a question is asked under and answered by.
fn question_name(question: &DecisionQuestion) -> &str {
    match question {
        DecisionQuestion::Bool { name, .. }
        | DecisionQuestion::Choice { name, .. }
        | DecisionQuestion::Score { name, .. } => name,
    }
}

/// Decode one asked question's answer, validating the wire kind and its kind
/// fields against the question that was asked.
fn decode_answer(
    question: &DecisionQuestion,
    name: &str,
    answer: &serde_json::Map<String, Value>,
) -> Result<DecisionAnswer, CallError> {
    match question {
        DecisionQuestion::Bool { .. } => {
            expect_answer_kind(answer, name, "predicate")?;
            Ok(DecisionAnswer::Bool {
                probability: answer_number(answer, name, "probability")?,
            })
        }
        DecisionQuestion::Choice { .. } => {
            expect_answer_kind(answer, name, "choice")?;
            let choice = answer
                .get("choice")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_answer_field(name, "choice"))?;
            let confidence = answer_number(answer, name, "confidence")?;
            let probabilities = answer
                .get("probabilities")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_answer_field(name, "probabilities"))?
                .iter()
                .map(|(value, probability)| {
                    probability
                        .as_f64()
                        .map(|probability| (value.clone(), probability))
                        .ok_or_else(|| invalid_answer_field(name, "probabilities"))
                })
                .collect::<Result<BTreeMap<String, f64>, CallError>>()?;
            Ok(DecisionAnswer::Choice {
                choice: choice.to_string(),
                confidence,
                probabilities,
            })
        }
        DecisionQuestion::Score { .. } => {
            expect_answer_kind(answer, name, "score")?;
            Ok(DecisionAnswer::Score {
                score: answer_number(answer, name, "score")?,
                confidence: answer_number(answer, name, "confidence")?,
            })
        }
    }
}

/// Require an answer's type discriminator to match the question's kind.
fn expect_answer_kind(
    answer: &serde_json::Map<String, Value>,
    name: &str,
    expected: &str,
) -> Result<(), CallError> {
    match answer.get("type").and_then(Value::as_str) {
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(CallError::Malformed(format!(
            "the answer for `{name}` has type `{actual}`, expected `{expected}`"
        ))),
        None => Err(CallError::Malformed(format!(
            "the answer for `{name}` has no string type"
        ))),
    }
}

/// Read a numeric answer field, rejecting an absent or non-numeric value.
fn answer_number(
    answer: &serde_json::Map<String, Value>,
    name: &str,
    field: &str,
) -> Result<f64, CallError> {
    answer
        .get(field)
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid_answer_field(name, field))
}

/// The uniform malformed-answer error for one invalid field.
fn invalid_answer_field(name: &str, field: &str) -> CallError {
    CallError::Malformed(format!("the answer for `{name}` has an invalid `{field}`"))
}

/// Decode the decisions `usage` tolerantly: only `input_tokens` is read, and
/// only when it is a non-negative integer; every other counter stays zero.
fn decode_usage(raw_usage: Option<&Value>) -> TokenUsage {
    let input_tokens = raw_usage
        .and_then(Value::as_object)
        .and_then(|usage| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    TokenUsage {
        input_tokens,
        ..TokenUsage::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Auth, RawResponse};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Settings with the auth shape each test asks for; the request
    /// coordinates are fixed so the encoding assertions are literal.
    fn settings(api_key: Option<&str>, auth_disabled: bool) -> ProviderSettings {
        ProviderSettings {
            url: "http://example.test/v1/decisions".to_string(),
            model: "decision-model".to_string(),
            api_key: api_key.map(str::to_string),
            auth_disabled,
            reasoning_effort: None,
            input_price_per_million_usd: None,
            cached_input_price_per_million_usd: None,
            output_price_per_million_usd: None,
        }
    }

    fn bool_question() -> DecisionQuestion {
        DecisionQuestion::Bool {
            name: "is_helpful".to_string(),
            instructions: "Decide whether the answer helps.".to_string(),
            true_criteria: "the answer helps".to_string(),
            false_criteria: "the answer misleads".to_string(),
        }
    }

    fn choice_question(choices: &[(&str, &str)]) -> DecisionQuestion {
        DecisionQuestion::Choice {
            name: "next_step".to_string(),
            instructions: "Pick the next step.".to_string(),
            choices: choices
                .iter()
                .map(|(value, description)| (value.to_string(), description.to_string()))
                .collect(),
        }
    }

    fn score_question(criteria: &[&str]) -> DecisionQuestion {
        DecisionQuestion::Score {
            name: "quality".to_string(),
            instructions: "Score the quality.".to_string(),
            criteria: criteria
                .iter()
                .map(|criterion| criterion.to_string())
                .collect(),
        }
    }

    /// The sorted keys of a JSON object, for the "no other key" assertions.
    fn keys(value: &Value) -> Vec<String> {
        let mut keys: Vec<String> = value
            .as_object()
            .expect("the encoded value is a JSON object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// The encoded question at the given index of a prepared request.
    fn encoded_question(outgoing: &Outgoing, index: usize) -> &Value {
        &outgoing.body["questions"][index]
    }

    #[test]
    fn when_request_prepared_given_bool_choice_and_score_questions_then_outgoing_has_settings_url_bearer_auth_and_exact_model_input_questions_body()
     {
        let settings = settings(Some("decision-secret"), false);
        let state = json!({"context": "the state value"});
        let questions = [
            bool_question(),
            choice_question(&[("first", "do the first"), ("second", "do the second")]),
            score_question(&["poor", "fine", "great"]),
        ];

        let outgoing = prepare_decisions(&settings, &state, &questions);

        assert_eq!(outgoing.url, "http://example.test/v1/decisions");
        assert_eq!(outgoing.auth, Auth::Bearer("decision-secret".to_string()));
        assert_eq!(keys(&outgoing.body), vec!["input", "model", "questions"]);
        assert_eq!(outgoing.body["model"], json!("decision-model"));
        assert_eq!(
            outgoing.body["input"],
            json!("{\"context\":\"the state value\"}")
        );
        let encoded = outgoing.body["questions"]
            .as_array()
            .expect("questions is a JSON array");
        assert_eq!(encoded.len(), 3);
        assert_eq!(encoded[0]["type"], json!("predicate"));
        assert_eq!(encoded[1]["type"], json!("choice"));
        assert_eq!(encoded[2]["type"], json!("score"));
    }

    #[test]
    fn when_bool_question_encoded_given_true_and_false_criteria_then_instructions_combine_with_single_blank_line()
     {
        let outgoing = prepare_decisions(
            &settings(Some("decision-secret"), false),
            &json!({}),
            &[bool_question()],
        );

        let encoded = encoded_question(&outgoing, 0);
        assert_eq!(keys(encoded), vec!["instructions", "name", "type"]);
        assert_eq!(encoded["name"], json!("is_helpful"));
        assert_eq!(encoded["type"], json!("predicate"));
        assert_eq!(
            encoded["instructions"],
            json!(
                "Decide whether the answer helps.\n\nTrue means: the answer helps\nFalse means: the answer misleads"
            )
        );
    }

    #[test]
    fn when_choice_question_encoded_given_ordered_choices_then_choices_are_value_description_objects_in_order()
     {
        let outgoing = prepare_decisions(
            &settings(Some("decision-secret"), false),
            &json!({}),
            &[choice_question(&[
                ("first", "do the first"),
                ("second", "do the second"),
            ])],
        );

        let encoded = encoded_question(&outgoing, 0);
        assert_eq!(
            keys(encoded),
            vec!["choices", "instructions", "name", "type"]
        );
        assert_eq!(encoded["name"], json!("next_step"));
        assert_eq!(encoded["type"], json!("choice"));
        assert_eq!(encoded["instructions"], json!("Pick the next step."));
        assert_eq!(
            encoded["choices"],
            json!([
                {"value": "first", "description": "do the first"},
                {"value": "second", "description": "do the second"},
            ])
        );
    }

    #[test]
    fn when_score_question_encoded_given_criteria_then_levels_are_label_objects_in_index_order() {
        let outgoing = prepare_decisions(
            &settings(Some("decision-secret"), false),
            &json!({}),
            &[score_question(&["poor", "fine", "great"])],
        );

        let encoded = encoded_question(&outgoing, 0);
        assert_eq!(
            keys(encoded),
            vec!["instructions", "levels", "name", "type"]
        );
        assert_eq!(encoded["name"], json!("quality"));
        assert_eq!(encoded["type"], json!("score"));
        assert_eq!(encoded["instructions"], json!("Score the quality."));
        assert_eq!(
            encoded["levels"],
            json!([{"label": "poor"}, {"label": "fine"}, {"label": "great"}])
        );
    }

    #[test]
    fn when_questions_encoded_given_empty_slice_empty_choices_and_empty_criteria_then_encoded_questions_and_arrays_are_empty()
     {
        let settings = settings(Some("decision-secret"), false);

        let empty_slice = prepare_decisions(&settings, &json!({}), &[]);
        assert_eq!(empty_slice.body["questions"], json!([]));

        let empty_arrays = prepare_decisions(
            &settings,
            &json!({}),
            &[choice_question(&[]), score_question(&[])],
        );
        let encoded = empty_arrays.body["questions"]
            .as_array()
            .expect("questions is a JSON array");
        assert_eq!(encoded.len(), 2);
        assert_eq!(encoded[0]["choices"], json!([]));
        assert_eq!(encoded[1]["levels"], json!([]));
    }

    #[test]
    fn when_state_serialized_given_null_state_then_input_is_null_string() {
        let outgoing =
            prepare_decisions(&settings(Some("decision-secret"), false), &Value::Null, &[]);

        assert_eq!(outgoing.body["input"], json!("null"));
        assert!(outgoing.body["input"].is_string());
    }

    #[test]
    fn when_auth_selected_given_key_presence_and_auth_disabled_then_bearer_or_none_matches_settings_rule()
     {
        let cases = [
            (
                Some("decision-secret"),
                false,
                Auth::Bearer("decision-secret".to_string()),
            ),
            (None, false, Auth::None),
            (Some("decision-secret"), true, Auth::None),
        ];

        for (api_key, auth_disabled, expected) in cases {
            let outgoing = prepare_decisions(&settings(api_key, auth_disabled), &json!({}), &[]);
            assert_eq!(
                outgoing.auth, expected,
                "api_key {api_key:?} with auth_disabled {auth_disabled}"
            );
        }
    }

    #[test]
    fn when_batch_constants_read_given_exported_constants_then_values_are_8_and_64() {
        assert_eq!(MIN_DECIDE_BATCH_ITEMS, 8);
        assert_eq!(MAX_DECIDE_BATCH_ITEMS, 64);
    }

    /// A 2xx raw response around a literal JSON body.
    fn raw_response(body: &str) -> RawResponse {
        RawResponse {
            status: 200,
            body: body.to_string(),
        }
    }

    /// A raw response with an explicit HTTP status around a literal JSON body.
    fn raw_with_status(status: i32, body: &str) -> RawResponse {
        RawResponse {
            status,
            body: body.to_string(),
        }
    }

    /// Decode and require a malformed error, returning its message.
    fn malformed_message(raw: RawResponse, questions: &[DecisionQuestion]) -> String {
        match decode_decisions(raw, questions) {
            Err(CallError::Malformed(message)) => message,
            Err(other) => panic!("expected a malformed error, got {other}"),
            Ok(_) => panic!("expected a malformed error, got a decoded response"),
        }
    }

    /// Decode and require an API error, returning its status and message.
    fn api_error(raw: RawResponse, questions: &[DecisionQuestion]) -> (i32, String) {
        match decode_decisions(raw, questions) {
            Err(CallError::Api { status, message }) => (status, message),
            Err(other) => panic!("expected an API error, got {other}"),
            Ok(_) => panic!("expected an API error, got a decoded response"),
        }
    }

    /// Decode and require a transport error, returning its message.
    fn transport_message(raw: RawResponse, questions: &[DecisionQuestion]) -> String {
        match decode_decisions(raw, questions) {
            Err(CallError::Transport(message)) => message,
            Err(other) => panic!("expected a transport error, got {other}"),
            Ok(_) => panic!("expected a transport error, got a decoded response"),
        }
    }

    #[test]
    fn when_valid_multi_question_response_decoded_given_bool_choice_and_score_answers_then_answers_keyed_by_name_with_per_kind_fields_and_input_tokens_42()
     {
        let questions = [
            bool_question(),
            choice_question(&[("first", "do the first"), ("second", "do the second")]),
            score_question(&["poor", "fine", "great"]),
        ];
        let body = r#"{
            "answers": [
                {"name": "is_helpful", "type": "predicate", "probability": 0.82},
                {"name": "next_step", "type": "choice", "choice": "second", "confidence": 0.91, "probabilities": {"first": 0.09, "second": 0.91}},
                {"name": "quality", "type": "score", "score": 7.5, "confidence": 0.75}
            ],
            "usage": {"input_tokens": 42}
        }"#;

        let response = decode_decisions(raw_response(body), &questions)
            .unwrap_or_else(|error| panic!("a well-formed decisions response decodes: {error}"));

        let mut expected = BTreeMap::new();
        expected.insert(
            "is_helpful".to_string(),
            DecisionAnswer::Bool { probability: 0.82 },
        );
        expected.insert(
            "next_step".to_string(),
            DecisionAnswer::Choice {
                choice: "second".to_string(),
                confidence: 0.91,
                probabilities: BTreeMap::from([
                    ("first".to_string(), 0.09),
                    ("second".to_string(), 0.91),
                ]),
            },
        );
        expected.insert(
            "quality".to_string(),
            DecisionAnswer::Score {
                score: 7.5,
                confidence: 0.75,
            },
        );
        assert_eq!(response.answers, expected);
        assert_eq!(
            response.usage,
            TokenUsage {
                input_tokens: 42,
                cached_input_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            }
        );
    }

    #[test]
    fn when_usage_decoded_given_absent_non_object_or_non_integer_input_tokens_then_zero_usage_and_success()
     {
        let questions = [bool_question()];
        let cases = [
            (
                "absent usage",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}]}"#,
            ),
            (
                "null usage",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": null}"#,
            ),
            (
                "numeric usage",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": 42}"#,
            ),
            (
                "array usage",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": []}"#,
            ),
            (
                "string usage",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": "42"}"#,
            ),
            (
                "empty usage object",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": {}}"#,
            ),
            (
                "absent input tokens",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": {"output_tokens": 9}}"#,
            ),
            (
                "negative input tokens",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": {"input_tokens": -1}}"#,
            ),
            (
                "string input tokens",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": {"input_tokens": "42"}}"#,
            ),
            (
                "fractional input tokens",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": {"input_tokens": 42.5}}"#,
            ),
            (
                "null input tokens",
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}], "usage": {"input_tokens": null}}"#,
            ),
        ];

        for (case, body) in cases {
            let response = decode_decisions(raw_response(body), &questions)
                .unwrap_or_else(|error| panic!("case {case} must decode: {error}"));
            assert_eq!(response.usage, TokenUsage::default(), "case {case}");
            assert_eq!(
                response.answers.get("is_helpful"),
                Some(&DecisionAnswer::Bool { probability: 0.5 }),
                "case {case}"
            );
        }
    }

    #[test]
    fn when_extra_answers_present_given_unrequested_names_then_only_requested_question_names_are_returned()
     {
        let questions = [bool_question()];
        let body = r#"{
            "answers": [
                {"name": "is_helpful", "type": "predicate", "probability": 0.6},
                {"name": "next_step", "type": "choice", "choice": "first", "confidence": 0.8, "probabilities": {"first": 0.8, "second": 0.2}},
                {"name": "unrequested_malformed", "type": "score", "score": "not a number", "confidence": 0.1},
                {"name": "unrequested_predicate", "type": "predicate", "probability": 0.3}
            ],
            "usage": {"input_tokens": 5}
        }"#;

        let response = decode_decisions(raw_response(body), &questions)
            .unwrap_or_else(|error| panic!("a well-formed response decodes: {error}"));

        assert_eq!(
            response.answers.keys().cloned().collect::<Vec<String>>(),
            vec!["is_helpful".to_string()]
        );
        assert_eq!(
            response.answers.get("is_helpful"),
            Some(&DecisionAnswer::Bool { probability: 0.6 })
        );
        assert_eq!(
            response.usage,
            TokenUsage {
                input_tokens: 5,
                cached_input_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            }
        );
    }

    #[test]
    fn when_question_slice_empty_given_well_formed_object_body_then_empty_answers_map_and_tolerant_usage()
     {
        let body = r#"{
            "answers": [
                {"name": "is_helpful", "type": "predicate", "probability": 0.9}
            ],
            "usage": {"input_tokens": 9, "cached_input_tokens": 3, "output_tokens": 500, "reasoning_tokens": 2}
        }"#;

        let response = decode_decisions(raw_response(body), &[]).unwrap_or_else(|error| {
            panic!("a well-formed response decodes with no questions: {error}")
        });

        assert_eq!(response.answers, BTreeMap::new());
        assert_eq!(
            response.usage,
            TokenUsage {
                input_tokens: 9,
                cached_input_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            }
        );
    }

    #[test]
    fn when_refusal_response_decoded_given_type_refusal_then_error_is_malformed_not_api_or_transport()
     {
        let questions = [bool_question()];
        let refusals = [
            (
                "refusal alongside a decodable answer",
                r#"{"type": "refusal", "answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}]}"#,
            ),
            (
                "refusal without answers",
                r#"{"type": "refusal", "reason": "the state cannot be judged"}"#,
            ),
        ];

        for (case, body) in refusals {
            let message = malformed_message(raw_response(body), &questions);
            assert!(!message.is_empty(), "case {case}: empty message");
        }

        // The refusal marker is the only top-level type that rejects a body a
        // well-formed answer set would otherwise satisfy.
        let response = decode_decisions(
            raw_response(
                r#"{"type": "answers", "answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}]}"#,
            ),
            &questions,
        )
        .unwrap_or_else(|error| panic!("a non-refusal body decodes: {error}"));
        assert_eq!(
            response.answers.get("is_helpful"),
            Some(&DecisionAnswer::Bool { probability: 0.5 })
        );
    }

    #[test]
    fn when_answers_missing_or_mismatched_given_absent_name_wrong_type_or_wrong_field_types_then_error_is_malformed()
     {
        let cases = [
            (
                "absent name",
                vec![bool_question()],
                r#"{"answers": [{"name": "other", "type": "predicate", "probability": 0.5}]}"#,
            ),
            (
                "bool answer typed choice",
                vec![bool_question()],
                r#"{"answers": [{"name": "is_helpful", "type": "choice", "probability": 0.5}]}"#,
            ),
            (
                "bool answer without a type",
                vec![bool_question()],
                r#"{"answers": [{"name": "is_helpful", "probability": 0.5}]}"#,
            ),
            (
                "bool answer with a non-string type",
                vec![bool_question()],
                r#"{"answers": [{"name": "is_helpful", "type": 7, "probability": 0.5}]}"#,
            ),
            (
                "bool probability is a string",
                vec![bool_question()],
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": "0.5"}]}"#,
            ),
            (
                "bool probability is absent",
                vec![bool_question()],
                r#"{"answers": [{"name": "is_helpful", "type": "predicate"}]}"#,
            ),
            (
                "bool probability is null",
                vec![bool_question()],
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": null}]}"#,
            ),
            (
                "bool probability is a boolean",
                vec![bool_question()],
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": true}]}"#,
            ),
            (
                "choice answer typed predicate",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "predicate", "choice": "first", "confidence": 0.8, "probabilities": {"first": 0.8}}]}"#,
            ),
            (
                "choice answer typed score",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "score", "choice": "first", "confidence": 0.8, "probabilities": {"first": 0.8}}]}"#,
            ),
            (
                "choice answer without a type",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "choice": "first", "confidence": 0.8, "probabilities": {"first": 0.8}}]}"#,
            ),
            (
                "choice value is not a string",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "choice", "choice": 7, "confidence": 0.8, "probabilities": {"first": 0.8}}]}"#,
            ),
            (
                "choice value is absent",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "choice", "confidence": 0.8, "probabilities": {"first": 0.8}}]}"#,
            ),
            (
                "choice confidence is a string",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "choice", "choice": "first", "confidence": "0.8", "probabilities": {"first": 0.8}}]}"#,
            ),
            (
                "choice confidence is absent",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "choice", "choice": "first", "probabilities": {"first": 0.8}}]}"#,
            ),
            (
                "choice probabilities are an array",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "choice", "choice": "first", "confidence": 0.8, "probabilities": [0.8]}]}"#,
            ),
            (
                "choice probabilities are absent",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "choice", "choice": "first", "confidence": 0.8}]}"#,
            ),
            (
                "choice probabilities carry a non-numeric value",
                vec![choice_question(&[("first", "do the first")])],
                r#"{"answers": [{"name": "next_step", "type": "choice", "choice": "first", "confidence": 0.8, "probabilities": {"first": "0.8"}}]}"#,
            ),
            (
                "score answer typed choice",
                vec![score_question(&["poor", "great"])],
                r#"{"answers": [{"name": "quality", "type": "choice", "score": 7.5, "confidence": 0.75}]}"#,
            ),
            (
                "score answer typed predicate",
                vec![score_question(&["poor", "great"])],
                r#"{"answers": [{"name": "quality", "type": "predicate", "score": 7.5, "confidence": 0.75}]}"#,
            ),
            (
                "score answer without a type",
                vec![score_question(&["poor", "great"])],
                r#"{"answers": [{"name": "quality", "score": 7.5, "confidence": 0.75}]}"#,
            ),
            (
                "score value is not numeric",
                vec![score_question(&["poor", "great"])],
                r#"{"answers": [{"name": "quality", "type": "score", "score": "7.5", "confidence": 0.75}]}"#,
            ),
            (
                "score value is absent",
                vec![score_question(&["poor", "great"])],
                r#"{"answers": [{"name": "quality", "type": "score", "confidence": 0.75}]}"#,
            ),
            (
                "score confidence is not numeric",
                vec![score_question(&["poor", "great"])],
                r#"{"answers": [{"name": "quality", "type": "score", "score": 7.5, "confidence": null}]}"#,
            ),
            (
                "score confidence is absent",
                vec![score_question(&["poor", "great"])],
                r#"{"answers": [{"name": "quality", "type": "score", "score": 7.5}]}"#,
            ),
            (
                "one valid and one invalid answer",
                vec![bool_question(), score_question(&["poor", "great"])],
                r#"{"answers": [
                    {"name": "is_helpful", "type": "predicate", "probability": 0.5},
                    {"name": "quality", "type": "score", "score": 7.5}
                ]}"#,
            ),
        ];

        for (case, questions, body) in cases {
            let message = malformed_message(raw_response(body), &questions);
            assert!(!message.is_empty(), "case {case}: empty message");
        }
    }

    #[test]
    fn when_answers_member_invalid_given_missing_or_non_array_answers_then_error_is_malformed_for_non_empty_questions()
     {
        let questions = [bool_question()];
        let cases = [
            ("no answers member", "{}"),
            ("answers is null", r#"{"answers": null}"#),
            ("answers is an object", r#"{"answers": {}}"#),
            (
                "answers is an object keyed by name",
                r#"{"answers": {"is_helpful": {"type": "predicate", "probability": 0.5}}}"#,
            ),
            ("answers is a string", r#"{"answers": "none"}"#),
            ("answers is a number", r#"{"answers": 42}"#),
            ("answers is a boolean", r#"{"answers": true}"#),
            (
                "usage only",
                r#"{"usage": {"input_tokens": 11}, "type": "answers"}"#,
            ),
        ];

        for (case, body) in cases {
            let message = malformed_message(raw_response(body), &questions);
            assert!(!message.is_empty(), "case {case}: empty message");
        }

        // No question was asked, so no answers member is demanded: there is
        // nothing a missing answer could leave unanswered.
        let response = decode_decisions(raw_response("{}"), &[])
            .unwrap_or_else(|error| panic!("an empty question slice decodes: {error}"));
        assert_eq!(response.answers, BTreeMap::new());
    }

    #[test]
    fn when_http_error_decoded_given_non_2xx_including_504_or_2xx_nested_error_then_api_error_carries_raw_status()
     {
        let questions = [bool_question()];
        let failures = [
            (
                "bad request",
                400,
                r#"{"detail": "the request was rejected"}"#,
            ),
            ("unauthorized", 401, r#"{"detail": "no key"}"#),
            ("forbidden", 403, r#"{"detail": "no access"}"#),
            ("server error", 500, r#"{"detail": "boom"}"#),
            (
                "gateway timeout",
                504,
                r#"{"detail": "upstream timed out"}"#,
            ),
            ("below the 2xx range", 199, r#"{"detail": "too early"}"#),
            (
                "at the 3xx boundary",
                300,
                r#"{"detail": "multiple choices"}"#,
            ),
            (
                "answers that would otherwise decode",
                500,
                r#"{"answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}]}"#,
            ),
        ];

        for (case, status, body) in failures {
            assert_eq!(
                api_error(raw_with_status(status, body), &questions),
                (status, body.to_string()),
                "case {case}"
            );
        }

        // A 2xx body carrying an error object is still an API failure, and it
        // carries the 2xx status the provider actually answered with.
        for status in [200, 201, 204] {
            assert_eq!(
                api_error(
                    raw_with_status(
                        status,
                        r#"{"error": {"message": "overloaded"}, "answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}]}"#,
                    ),
                    &questions,
                ),
                (status, "overloaded".to_string()),
                "status {status}"
            );
        }
    }

    #[test]
    fn when_nested_error_message_given_string_message_or_no_usable_message_then_api_message_is_string_or_raw_body()
     {
        let questions = [bool_question()];
        let cases = [
            (
                "nested string message",
                400,
                r#"{"error": {"message": "the request was rejected"}}"#,
                "the request was rejected",
            ),
            (
                "nested string message on a 2xx status",
                200,
                r#"{"error": {"message": "overloaded"}}"#,
                "overloaded",
            ),
            (
                "nested numeric message",
                429,
                r#"{"error": {"message": 42}}"#,
                r#"{"error": {"message": 42}}"#,
            ),
            (
                "nested object message",
                502,
                r#"{"error": {"message": {"detail": "no"}}}"#,
                r#"{"error": {"message": {"detail": "no"}}}"#,
            ),
            (
                "nested error without a message",
                500,
                r#"{"error": {"code": "server_error"}}"#,
                r#"{"error": {"code": "server_error"}}"#,
            ),
        ];

        for (case, status, body, expected_message) in cases {
            assert_eq!(
                api_error(raw_with_status(status, body), &questions),
                (status, expected_message.to_string()),
                "case {case}"
            );
        }

        // A null error is not an error object: the answer set decides, and a
        // well-formed one decodes.
        let response = decode_decisions(
            raw_with_status(
                200,
                r#"{"error": null, "answers": [{"name": "is_helpful", "type": "predicate", "probability": 0.5}]}"#,
            ),
            &questions,
        )
        .unwrap_or_else(|error| panic!("a null error object decodes: {error}"));
        assert_eq!(
            response.answers.get("is_helpful"),
            Some(&DecisionAnswer::Bool { probability: 0.5 })
        );
    }

    #[test]
    fn when_body_unparseable_given_non_json_or_non_object_body_then_transport_error_with_status_takes_precedence_over_status_check()
     {
        let questions = [bool_question()];

        // A body that is not JSON is a transport failure whatever the status
        // says, so a 4xx or 5xx never masks it as an API error.
        for status in [200, 400, 504] {
            for body in ["not json", r#"{"answers": [}"#, ""] {
                let message = transport_message(raw_with_status(status, body), &questions);
                assert!(
                    message.starts_with(&format!("invalid JSON response (HTTP {status}): ")),
                    "status {status}, body {body:?}: unexpected message {message}"
                );
            }
        }

        // Valid JSON that is not an object is unparseable as a response too,
        // and the status is still named.
        for status in [200, 299, 300, 400, 504] {
            for body in ["[]", r#""hello""#, "42", "null", "true"] {
                let message = transport_message(raw_with_status(status, body), &questions);
                assert!(
                    message.starts_with(&format!("invalid JSON response (HTTP {status}): ")),
                    "status {status}, body {body}: unexpected message {message}"
                );
            }
        }
    }

    /// The trait-boundary fake: a fixed per-item result sequence plus a record
    /// of the slices each call received. Interior mutability is test-harness
    /// scaffolding, not production state.
    struct FakeRunner {
        results: Vec<Result<DecisionResponse, String>>,
        calls: Mutex<Vec<(Vec<Value>, Vec<DecisionQuestion>)>>,
    }

    impl FakeRunner {
        fn new(results: Vec<Result<DecisionResponse, String>>) -> FakeRunner {
            FakeRunner {
                results,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(Vec<Value>, Vec<DecisionQuestion>)> {
            self.calls
                .lock()
                .expect("the fake runner's call log is never poisoned")
                .clone()
        }
    }

    impl DecisionRunner for FakeRunner {
        fn decide_batch(
            &self,
            states: &[Value],
            questions: &[DecisionQuestion],
        ) -> Vec<Result<DecisionResponse, String>> {
            self.calls
                .lock()
                .expect("the fake runner's call log is never poisoned")
                .push((states.to_vec(), questions.to_vec()));
            self.results.clone()
        }
    }

    /// A literal response around one bool answer and one usage count.
    fn answered_response(probability: f64, input_tokens: u64) -> DecisionResponse {
        let mut answers = BTreeMap::new();
        answers.insert(
            "is_helpful".to_string(),
            DecisionAnswer::Bool { probability },
        );
        DecisionResponse {
            answers,
            usage: TokenUsage {
                input_tokens,
                ..TokenUsage::default()
            },
        }
    }

    #[test]
    fn when_handle_cloned_given_same_and_different_runner_instances_then_clone_equals_original_and_same_runner_but_not_different_runner()
     {
        let runner: Arc<dyn DecisionRunner> = Arc::new(FakeRunner::new(Vec::new()));
        let handle = DecisionHandle::new(Arc::clone(&runner));
        let clone = handle.clone();
        let same_runner = DecisionHandle::new(Arc::clone(&runner));
        let different_runner = DecisionHandle::new(Arc::new(FakeRunner::new(Vec::new())));

        assert_eq!(clone, handle);
        assert_eq!(same_runner, handle);
        assert_ne!(different_runner, handle);
    }

    #[test]
    fn when_decide_batch_called_given_a_batch_of_states_then_one_ordered_result_per_state_and_exact_slices_forwarded_to_runner()
     {
        let results = vec![
            Ok(answered_response(0.25, 3)),
            Err("the second state failed".to_string()),
            Ok(answered_response(0.75, 9)),
        ];
        let runner = Arc::new(FakeRunner::new(results.clone()));
        let handle = DecisionHandle::new(runner.clone());
        let states = vec![
            json!({"index": 0}),
            json!({"index": 1}),
            json!({"index": 2}),
        ];
        let questions = vec![bool_question(), score_question(&["low", "high"])];

        let decided = handle.decide_batch(&states, &questions);

        assert_eq!(decided.len(), 3);
        assert_eq!(decided, results);
        assert_eq!(runner.calls(), vec![(states, questions)]);
    }

    #[test]
    fn when_debug_representation_produced_given_handle_with_non_debug_runner_then_it_identifies_the_handle()
     {
        let handle = DecisionHandle::new(Arc::new(FakeRunner::new(Vec::new())));

        assert_eq!(format!("{handle:?}"), "DecisionHandle");
    }

    #[test]
    fn when_decide_batch_called_given_a_single_state_then_a_one_element_result_vector_is_returned()
    {
        let result = Ok(answered_response(0.5, 4));
        let runner = Arc::new(FakeRunner::new(vec![result.clone()]));
        let handle = DecisionHandle::new(runner);

        let decided = handle.decide_batch(&[json!({"only": true})], &[bool_question()]);

        assert_eq!(decided, vec![result]);
    }

    /// One scripted answer at the transport boundary: a raw response handed
    /// back after an optional delay, or a failure raised before any response
    /// exists.
    enum ScriptedAnswer {
        Respond {
            status: i32,
            body: String,
            delay_ms: u64,
        },
        Fail(CallError),
    }

    impl ScriptedAnswer {
        /// The 2xx body the existing decoder reads as one bool answer.
        fn answered(probability: f64, input_tokens: u64) -> ScriptedAnswer {
            ScriptedAnswer::Respond {
                status: 200,
                body: json!({
                    "answers": [
                        {"name": "is_helpful", "type": "predicate", "probability": probability}
                    ],
                    "usage": {"input_tokens": input_tokens},
                })
                .to_string(),
                delay_ms: 0,
            }
        }

        /// The same answer, held back long enough for a sibling to finish first.
        fn delayed(mut self, delay_ms: u64) -> ScriptedAnswer {
            if let ScriptedAnswer::Respond {
                delay_ms: ref mut delay,
                ..
            } = self
            {
                *delay = delay_ms;
            }
            self
        }
    }

    /// The transport-boundary stand-in: one scripted answer per encoded state
    /// in the request body, a log of every request body received, the order
    /// sends completed in, and the peak number of concurrent sends. It stands
    /// only where a network would be.
    struct ScriptedTransport {
        answers: Mutex<BTreeMap<String, ScriptedAnswer>>,
        requests: Mutex<Vec<Value>>,
        completed: Mutex<Vec<String>>,
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    impl ScriptedTransport {
        fn new(answers: Vec<(String, ScriptedAnswer)>) -> ScriptedTransport {
            ScriptedTransport {
                answers: Mutex::new(answers.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
                completed: Mutex::new(Vec::new()),
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
            }
        }

        fn requests(&self) -> Vec<Value> {
            self.requests
                .lock()
                .expect("the stand-in's request log is never poisoned")
                .clone()
        }

        fn completed(&self) -> Vec<String> {
            self.completed
                .lock()
                .expect("the stand-in's completion log is never poisoned")
                .clone()
        }

        fn peak_concurrency(&self) -> usize {
            self.peak.load(Ordering::SeqCst)
        }

        fn request_inputs(&self) -> Vec<String> {
            let mut inputs: Vec<String> = self
                .requests()
                .iter()
                .map(|body| body["input"].as_str().unwrap_or_default().to_string())
                .collect();
            inputs.sort();
            inputs
        }
    }

    impl crate::api::Transport for ScriptedTransport {
        fn send(&self, outgoing: &Outgoing) -> Result<RawResponse, CallError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            self.requests
                .lock()
                .expect("the stand-in's request log is never poisoned")
                .push(outgoing.body.clone());

            let key = encoded_state_key(outgoing);
            let scripted = self
                .answers
                .lock()
                .expect("the stand-in's script is never poisoned")
                .remove(&key);
            let sent = match scripted {
                Some(ScriptedAnswer::Respond {
                    status,
                    body,
                    delay_ms,
                }) => {
                    if delay_ms > 0 {
                        std::thread::sleep(Duration::from_millis(delay_ms));
                    }
                    Ok(RawResponse { status, body })
                }
                Some(ScriptedAnswer::Fail(error)) => Err(error),
                None => Err(CallError::Transport(format!(
                    "unscripted request for state {key}"
                ))),
            };

            self.completed
                .lock()
                .expect("the stand-in's completion log is never poisoned")
                .push(key);
            self.active.fetch_sub(1, Ordering::SeqCst);
            sent
        }
    }

    /// The encoded state a request carries, which is the key its answer is
    /// scripted under.
    fn encoded_state_key(outgoing: &Outgoing) -> String {
        outgoing.body["input"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// The wire state text for the item at an index.
    fn state_key(index: usize) -> String {
        format!("{{\"item\":{index}}}")
    }

    /// The state value for the item at an index.
    fn state_value(index: usize) -> Value {
        json!({"item": index})
    }

    #[test]
    fn when_deciding_batch_given_n_states_then_sends_one_request_per_item_and_returns_results_in_input_order()
     {
        let transport = Arc::new(ScriptedTransport::new(vec![
            (state_key(0), ScriptedAnswer::answered(0.1, 11)),
            (state_key(1), ScriptedAnswer::answered(0.2, 22)),
            (state_key(2), ScriptedAnswer::answered(0.3, 33)),
        ]));
        let runner = ParallelDecisionRunner::new(
            settings(Some("decision-secret"), false),
            transport.clone(),
        );

        let decided = runner.decide_batch(
            &[state_value(0), state_value(1), state_value(2)],
            &[bool_question()],
        );

        assert_eq!(
            decided,
            vec![
                Ok(answered_response(0.1, 11)),
                Ok(answered_response(0.2, 22)),
                Ok(answered_response(0.3, 33)),
            ]
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            transport.request_inputs(),
            vec![state_key(0), state_key(1), state_key(2)]
        );
        assert_eq!(requests[0]["model"], json!("decision-model"));
        assert_eq!(requests[0]["questions"][0]["name"], json!("is_helpful"));
    }

    #[test]
    fn when_deciding_batch_given_more_than_eight_items_then_completes_all_with_at_most_eight_concurrent_workers()
     {
        let items = 20;
        let states: Vec<Value> = (0..items).map(state_value).collect();
        let answers: Vec<(String, ScriptedAnswer)> = (0..items)
            .map(|index| {
                let probability = index as f64 / 100.0;
                (
                    state_key(index),
                    ScriptedAnswer::answered(probability, index as u64).delayed(5),
                )
            })
            .collect();
        let transport = Arc::new(ScriptedTransport::new(answers));
        let runner = ParallelDecisionRunner::new(
            settings(Some("decision-secret"), false),
            transport.clone(),
        );

        let decided = runner.decide_batch(&states, &[bool_question()]);

        let expected: Vec<Result<DecisionResponse, String>> = (0..items)
            .map(|index| Ok(answered_response(index as f64 / 100.0, index as u64)))
            .collect();
        assert_eq!(decided, expected);
        assert_eq!(transport.request_inputs().len(), items);

        let peak = transport.peak_concurrency();
        assert!(
            peak <= 8,
            "the batch ran {peak} sends at once, above the 8-worker limit"
        );
        assert!(
            peak > 1,
            "the batch never sent two requests at once: peak {peak}"
        );
    }

    #[test]
    fn when_deciding_batch_given_http_504_then_sends_exactly_one_request_for_that_item() {
        let transport = Arc::new(ScriptedTransport::new(vec![
            (
                state_key(0),
                ScriptedAnswer::Respond {
                    status: 504,
                    body: r#"{"detail": "upstream timed out"}"#.to_string(),
                    delay_ms: 0,
                },
            ),
            (state_key(1), ScriptedAnswer::answered(0.5, 5)),
        ]));
        let runner = ParallelDecisionRunner::new(
            settings(Some("decision-secret"), false),
            transport.clone(),
        );

        let decided = runner.decide_batch(&[state_value(0), state_value(1)], &[bool_question()]);

        assert_eq!(
            decided,
            vec![
                Err("API error 504: {\"detail\": \"upstream timed out\"}".to_string()),
                Ok(answered_response(0.5, 5)),
            ]
        );
        let timed_out_requests = transport
            .requests()
            .iter()
            .filter(|body| body["input"] == json!("{\"item\":0}"))
            .count();
        assert_eq!(
            timed_out_requests, 1,
            "a 504 must be sent exactly once, never retried"
        );
    }

    #[test]
    fn when_deciding_batch_given_empty_single_or_over_sixty_four_states_then_executes_without_enforcing_batch_bounds()
     {
        // Zero items: no request, no result.
        let empty_transport = Arc::new(ScriptedTransport::new(Vec::new()));
        let empty_runner = ParallelDecisionRunner::new(
            settings(Some("decision-secret"), false),
            empty_transport.clone(),
        );
        let empty = empty_runner.decide_batch(&[], &[bool_question()]);
        assert_eq!(empty, Vec::new());
        assert_eq!(empty_transport.requests().len(), 0);

        // The minimum: one item below the exported batch minimum still runs.
        let single_transport = Arc::new(ScriptedTransport::new(vec![(
            state_key(0),
            ScriptedAnswer::answered(0.4, 4),
        )]));
        let single_runner = ParallelDecisionRunner::new(
            settings(Some("decision-secret"), false),
            single_transport.clone(),
        );
        let single = single_runner.decide_batch(&[state_value(0)], &[bool_question()]);
        assert_eq!(single, vec![Ok(answered_response(0.4, 4))]);
        assert_eq!(single_transport.requests().len(), 1);

        // Above the exported batch maximum: the slice is decided as given.
        let items = 65;
        let many_states: Vec<Value> = (0..items).map(state_value).collect();
        let many_answers: Vec<(String, ScriptedAnswer)> = (0..items)
            .map(|index| {
                (
                    state_key(index),
                    ScriptedAnswer::answered(index as f64 / 100.0, index as u64),
                )
            })
            .collect();
        let many_transport = Arc::new(ScriptedTransport::new(many_answers));
        let many_runner = ParallelDecisionRunner::new(
            settings(Some("decision-secret"), false),
            many_transport.clone(),
        );

        let many = many_runner.decide_batch(&many_states, &[bool_question()]);

        let expected: Vec<Result<DecisionResponse, String>> = (0..items)
            .map(|index| Ok(answered_response(index as f64 / 100.0, index as u64)))
            .collect();
        assert_eq!(many, expected);
        assert_eq!(many_transport.requests().len(), items);
    }

    #[test]
    fn when_deciding_batch_given_one_item_fails_then_isolates_its_error_string_and_siblings_succeed()
     {
        let cases = [
            (
                "a transport failure",
                ScriptedAnswer::Fail(CallError::Transport("connection reset by peer".to_string())),
                "transport error: connection reset by peer",
            ),
            (
                "an API error body",
                ScriptedAnswer::Respond {
                    status: 500,
                    body: r#"{"detail": "boom"}"#.to_string(),
                    delay_ms: 0,
                },
                "API error 500: {\"detail\": \"boom\"}",
            ),
            (
                "a malformed answer set",
                ScriptedAnswer::Respond {
                    status: 200,
                    body: "{}".to_string(),
                    delay_ms: 0,
                },
                "malformed response: the response carried no answer for `is_helpful`",
            ),
            (
                "a body that is not a JSON object",
                ScriptedAnswer::Respond {
                    status: 200,
                    body: "[]".to_string(),
                    delay_ms: 0,
                },
                "transport error: invalid JSON response (HTTP 200): invalid type: expected a JSON object",
            ),
        ];

        for (case, failing, expected_error) in cases {
            let transport = Arc::new(ScriptedTransport::new(vec![
                (state_key(0), ScriptedAnswer::answered(0.2, 2)),
                (state_key(1), failing),
                (state_key(2), ScriptedAnswer::answered(0.6, 6)),
            ]));
            let runner = ParallelDecisionRunner::new(
                settings(Some("decision-secret"), false),
                transport.clone(),
            );

            let decided = runner.decide_batch(
                &[state_value(0), state_value(1), state_value(2)],
                &[bool_question()],
            );

            assert_eq!(
                decided,
                vec![
                    Ok(answered_response(0.2, 2)),
                    Err(expected_error.to_string()),
                    Ok(answered_response(0.6, 6)),
                ],
                "case {case}"
            );
            assert_eq!(transport.requests().len(), 3, "case {case}");
        }
    }

    #[test]
    fn when_deciding_batch_given_later_item_completes_before_earlier_one_then_earlier_result_stays_in_earlier_position()
     {
        let transport = Arc::new(ScriptedTransport::new(vec![
            (state_key(0), ScriptedAnswer::answered(0.1, 10).delayed(100)),
            (state_key(1), ScriptedAnswer::answered(0.9, 90)),
        ]));
        let runner = ParallelDecisionRunner::new(
            settings(Some("decision-secret"), false),
            transport.clone(),
        );

        let decided = runner.decide_batch(&[state_value(0), state_value(1)], &[bool_question()]);

        assert_eq!(
            transport.completed(),
            vec![state_key(1), state_key(0)],
            "the later item must finish first for this case to mean anything"
        );
        assert_eq!(
            decided,
            vec![
                Ok(answered_response(0.1, 10)),
                Ok(answered_response(0.9, 90))
            ],
            "the earlier item keeps the earlier position"
        );
    }
}
