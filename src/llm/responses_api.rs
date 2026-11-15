//! The responses provider: OpenAI's `/v1/responses` wire format.
//!
//! The loop's transcript stays chat-shaped; [`ResponsesProvider::prepare`]
//! projects it into the `input` item array the responses API expects (one item
//! per source element) and sends flat tool definitions, a `reasoning` object
//! and `store: false`. [`ResponsesProvider::decode`] turns the wire's `output`
//! items -- `function_call` and `message` -- back into the same [`Message`] the
//! chat provider produces, so a phase can be served by the giga provider without
//! a second transcript type.
//!
//! Both operations are pure: nothing here touches the network, the environment
//! or a clock, so the whole provider is asserted against literal JSON with no
//! fixture, no key and no network.

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::api::{self, ApiError, CallError, Message, Outgoing, RawResponse, Role, ToolCall};
use crate::llm::{LlmProvider, Prepared, factory};
use crate::tools::{Phase, Tool};

/// The decoded shape of a responses body: the `output` item array, the
/// optional `error` object, and the completion metadata. `output` items and
/// the metadata are left as raw JSON because the wire mixes known and unknown
/// item types and shapes, and degenerate metadata must never invalidate an
/// otherwise decodable reply.
#[derive(Deserialize)]
struct ResponsesResponse {
    #[serde(default)]
    output: Option<Vec<Value>>,
    #[serde(default)]
    error: Option<ApiError>,
    #[serde(default)]
    status: Option<Value>,
    #[serde(default)]
    incomplete_details: Option<Value>,
    #[serde(default)]
    usage: Option<Value>,
}

/// A provider that speaks OpenAI's `/v1/responses` wire format.
pub struct ResponsesProvider {
    settings: factory::ProviderSettings,
}

impl ResponsesProvider {
    pub fn new(settings: factory::ProviderSettings) -> ResponsesProvider {
        ResponsesProvider { settings }
    }

    /// Build one request with exactly `tools` advertised. The ordinary
    /// `prepare` passes the phase's flat tool list; the compaction-only
    /// `prepare_tool_free` passes an empty list, which is this wire's own
    /// "advertise no tools" form.
    fn prepare_with_tools(&self, messages: &[Message], tools: Vec<Value>) -> Prepared {
        let input = project(messages);
        // The context is the transcript's own encoding, through the same
        // `serde_json` the transport uses: it cannot fail, so the fallback is
        // `0` and there is no error path.
        let context_bytes = serde_json::to_string(&input)
            .map(|json| json.len())
            .unwrap_or(0);

        let mut body = Map::new();
        body.insert(
            "model".to_string(),
            Value::String(self.settings.model.clone()),
        );
        body.insert("input".to_string(), Value::Array(input));
        body.insert("tools".to_string(), Value::Array(tools));
        body.insert("store".to_string(), Value::Bool(false));

        // `temperature`, `top_p` and `thinking` are never sent: this wire
        // format controls depth through `reasoning` alone.
        if let Some(effort) = self.settings.reasoning_effort.as_deref() {
            let effort = effort.trim();
            if !effort.eq_ignore_ascii_case("none") {
                body.insert("reasoning".to_string(), json!({ "effort": effort }));
            }
        }

        Prepared {
            outgoing: Outgoing {
                url: self.settings.url.clone(),
                auth: self.settings.auth(),
                body: Value::Object(body),
            },
            context_bytes,
        }
    }
}

impl LlmProvider for ResponsesProvider {
    fn name(&self) -> &'static str {
        "responses"
    }

    fn prepare(&self, messages: &[Message], phase: Phase) -> Prepared {
        self.prepare_with_tools(messages, flatten_tools(phase))
    }

    fn prepare_tool_free(&self, messages: &[Message], _phase: Phase) -> Prepared {
        self.prepare_with_tools(messages, Vec::new())
    }

    fn decode(&self, raw: RawResponse) -> Result<Message, CallError> {
        let status = raw.status;
        // Parse to a `Value` first so a body that is valid JSON but not an
        // object (serde's derived struct deserialization accepts a sequence) is
        // still rejected as a transport error.
        let value: Value =
            serde_json::from_str(&raw.body).map_err(|e| transport_error(status, &e))?;
        if !value.is_object() {
            let e: serde_json::Error =
                serde::de::Error::custom("invalid type: expected a JSON object");
            return Err(transport_error(status, &e));
        }
        let response: ResponsesResponse =
            serde_json::from_value(value).map_err(|e| transport_error(status, &e))?;

        if !(200..300).contains(&status) {
            let message = response
                .error
                .as_ref()
                .map(ApiError::message)
                .unwrap_or_else(|| raw.body.clone());
            return Err(CallError::Api { status, message });
        }

        // A 2xx response carrying an `error` object is still an API error.
        if let Some(error) = &response.error {
            return Err(CallError::Api {
                status,
                message: error.message(),
            });
        }

        // Only the wire's exact incomplete/max-output-token pair marks the
        // turn truncated: an absent, null, or differently shaped status or
        // reason is ordinary metadata and never changes decoding.
        let truncated = reached_max_output_tokens(
            response.status.as_ref(),
            response.incomplete_details.as_ref(),
        );
        let usage = decode_responses_usage(response.usage.as_ref());

        // The exact signal is the only case where the provider may legitimately
        // send nothing to replay: an absent or empty output then decodes to an
        // empty assistant turn instead of the ordinary no-output error.
        let output = match response.output {
            Some(output) => output,
            None if truncated => Vec::new(),
            None => return Err(no_output_items()),
        };

        let mut text = String::new();
        let mut calls = Vec::new();
        let mut explicit_empty_message = false;
        for item in &output {
            match item.get("type").and_then(Value::as_str) {
                Some("function_call") => calls.push(ToolCall {
                    id: string_field(item, "call_id"),
                    kind: "function".to_string(),
                    function: api::FunctionCall {
                        name: string_field(item, "name"),
                        arguments: string_field(item, "arguments"),
                    },
                }),
                Some("message") => {
                    text.push_str(&output_text(item));
                    explicit_empty_message |= is_empty_assistant_message(item);
                }
                // Reasoning items and item types we do not model carry nothing
                // the loop replays, so they are ignored.
                _ => {}
            }
        }

        let content = (!text.is_empty()).then_some(text);
        let tool_calls = (!calls.is_empty()).then_some(calls);
        let commentary = is_commentary_only_output(&output);
        // An explicit empty assistant message is itself a complete turn: the
        // assistant answered with nothing, which the loop ends like any other
        // tool-free turn. Every other shape that yields neither text nor calls
        // is still malformed.
        if content.is_none() && tool_calls.is_none() && !truncated && !explicit_empty_message {
            return Err(no_output_items());
        }

        Ok(Message {
            role: Role::Assistant,
            content,
            tool_calls,
            tool_call_id: None,
            reasoning_content: None,
            extra: Map::new(),
            usage,
            truncated,
            commentary,
        })
    }
}

/// Decode the Responses API `usage` object tolerantly. Absent, `null`,
/// non-object, or wholly non-numeric usage yields no usage at all; each counter
/// that does not have a valid non-negative integer value simply contributes
/// zero. The nested cached and reasoning counters are subsets of their parent
/// totals, never additions to them.
fn decode_responses_usage(raw_usage: Option<&Value>) -> Option<api::TokenUsage> {
    let object = raw_usage?.as_object()?;
    let input_tokens = object.get("input_tokens").and_then(Value::as_u64);
    let cached_input_tokens = object
        .get("input_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    let output_tokens = object.get("output_tokens").and_then(Value::as_u64);
    let reasoning_tokens = object
        .get("output_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64);

    if input_tokens.is_none()
        && cached_input_tokens.is_none()
        && output_tokens.is_none()
        && reasoning_tokens.is_none()
    {
        return None;
    }

    Some(api::TokenUsage {
        input_tokens: input_tokens.unwrap_or(0),
        cached_input_tokens: cached_input_tokens.unwrap_or(0),
        output_tokens: output_tokens.unwrap_or(0),
        reasoning_tokens: reasoning_tokens.unwrap_or(0),
    })
}

/// Whether the response reports the one exact output-limit signal: a status
/// string of `incomplete` and an `incomplete_details.reason` string of
/// `max_output_tokens`. Every other metadata shape -- absent, `null`, a
/// different type, or a different value -- is not the signal.
fn reached_max_output_tokens(status: Option<&Value>, incomplete_details: Option<&Value>) -> bool {
    status.and_then(Value::as_str) == Some("incomplete")
        && incomplete_details
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
            == Some("max_output_tokens")
}

/// Whether an output item is the wire's explicit empty assistant message: a
/// `message` item addressed to the assistant whose `content` array is present
/// and empty. Only that exact shape is a complete tool-free turn; a `message`
/// item missing its role or its content stays unusable output.
fn is_empty_assistant_message(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("message")
        && item.get("role").and_then(Value::as_str) == Some("assistant")
        && item
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.is_empty())
}

/// Whether `output` carries at least one `message` item marked with exact
/// `"commentary"` phase metadata and no `message` item with any other or
/// absent phase.
fn is_commentary_only_output(output: &[Value]) -> bool {
    let mut saw_commentary = false;
    for item in output {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        if item.get("phase").and_then(Value::as_str) == Some("commentary") {
            saw_commentary = true;
        } else {
            return false;
        }
    }
    saw_commentary
}

/// The one malformed-response message, shared by a missing `output` and an
/// array that yields neither text nor calls.
fn no_output_items() -> CallError {
    CallError::Malformed("the response carried no output items".to_string())
}

/// The one transport-error shape, matching the chat provider's wording.
fn transport_error(status: i32, error: &serde_json::Error) -> CallError {
    CallError::Transport(format!(
        "invalid JSON response (HTTP {}): {}",
        status, error
    ))
}

/// Project the chat-shaped transcript into responses `input` items, in order,
/// one item per source element. `reasoning_content`, `extra`, `tool_calls` and
/// `tool_call_id` are never sent as such: the narration becomes an assistant
/// content item, calls become `function_call` items and tool results become
/// `function_call_output` items.
fn project(messages: &[Message]) -> Vec<Value> {
    let mut input = Vec::new();

    for message in messages {
        match message.role {
            Role::System | Role::User => {
                let role = if message.role == Role::System {
                    "system"
                } else {
                    "user"
                };
                input.push(json!({
                    "role": role,
                    "content": message.content.as_deref().unwrap_or(""),
                }));
            }
            Role::Assistant => {
                // Only non-blank narration is a content item; a tool-only turn
                // contributes just its calls.
                if let Some(text) = message.content.as_deref()
                    && !text.trim().is_empty()
                {
                    input.push(json!({ "role": "assistant", "content": text }));
                }
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.function.name,
                            "arguments": call.function.arguments,
                        }));
                    }
                }
            }
            Role::Tool => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id.as_deref().unwrap_or(""),
                    "output": message.content.as_deref().unwrap_or(""),
                }));
            }
        }
    }

    input
}

/// Flatten the phase's tool definitions into the responses wire shape:
/// `{"type","name","description","parameters"}`, with no nested `function`
/// object.
fn flatten_tools(phase: Phase) -> Vec<Value> {
    Tool::definitions(phase)
        .into_iter()
        .map(|definition| {
            json!({
                "type": definition.kind,
                "name": definition.function.name,
                "description": definition.function.description,
                "parameters": serde_json::to_value(&definition.function.parameters)
                    .unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// Read a string field, defaulting to the empty string when it is missing or
/// is not a string: a degenerate item can never panic.
fn string_field(item: &Value, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Concatenate a `message` item's `output_text` parts, ignoring every other
/// part type.
fn output_text(item: &Value) -> String {
    let mut text = String::new();
    if let Some(parts) = item.get("content").and_then(Value::as_array) {
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("output_text")
                && let Some(chunk) = part.get("text").and_then(Value::as_str)
            {
                text.push_str(chunk);
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Auth, FunctionCall, TokenUsage, ToolCall};
    use crate::llm::factory::ProviderSettings;
    use serde_json::Value;

    /// A provider whose transport coordinates do not matter to `prepare`.
    fn provider(reasoning_effort: Option<&str>) -> ResponsesProvider {
        ResponsesProvider::new(ProviderSettings {
            url: "http://example.test/v1/responses".to_string(),
            model: "test-model".to_string(),
            api_key: Some("secret".to_string()),
            auth_disabled: false,
            reasoning_effort: reasoning_effort.map(str::to_string),
            input_price_per_million_usd: None,
            cached_input_price_per_million_usd: None,
            output_price_per_million_usd: None,
        })
    }

    fn raw(status: i32, body: &str) -> RawResponse {
        RawResponse {
            status,
            body: body.to_string(),
        }
    }

    fn decoded(provider: &ResponsesProvider, raw: RawResponse) -> Message {
        match provider.decode(raw) {
            Ok(message) => message,
            Err(error) => panic!("expected a decoded message, got {}", error),
        }
    }

    fn decode_error(provider: &ResponsesProvider, raw: RawResponse) -> CallError {
        match provider.decode(raw) {
            Ok(_) => panic!("expected a decode error"),
            Err(error) => error,
        }
    }

    /// The request body's keys, sorted, for the "no other key" assertion.
    fn body_keys(body: &Value) -> Vec<String> {
        let mut keys: Vec<String> = body
            .as_object()
            .expect("the prepared body is a JSON object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// A tool call as the loop builds one.
    fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        }
    }

    /// An assistant message, optionally narrating and optionally calling tools.
    fn assistant(content: Option<&str>, calls: Option<Vec<ToolCall>>) -> Message {
        Message {
            role: Role::Assistant,
            content: content.map(str::to_string),
            tool_calls: calls,
            tool_call_id: None,
            reasoning_content: None,
            extra: Map::new(),
            usage: None,
            truncated: false,
            commentary: false,
        }
    }

    /// System and user messages project to `{"role","content"}` verbatim.
    #[test]
    fn projection_carries_system_and_user_text_verbatim() {
        let messages = vec![Message::system("sys"), Message::user("hi")];
        let prepared = provider(None).prepare(&messages, Phase::Code);

        assert_eq!(
            prepared.outgoing.body["input"],
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
            ])
        );
    }

    /// Absent text is the empty string, never `null`.
    #[test]
    fn projection_uses_the_empty_string_for_absent_text() {
        let messages = vec![Message {
            role: Role::System,
            content: None,
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
            extra: Map::new(),
            usage: None,
            truncated: false,
            commentary: false,
        }];
        let prepared = provider(None).prepare(&messages, Phase::Code);

        assert_eq!(prepared.outgoing.body["input"][0]["content"], json!(""));
        assert!(!prepared.outgoing.body["input"][0]["content"].is_null());
    }

    /// Narration comes first, then one `function_call` per entry, then the
    /// tool result -- all in transcript order, with both call ids taken from
    /// their source fields.
    #[test]
    fn projection_keeps_order_and_takes_call_ids_from_their_sources() {
        let messages = vec![
            Message::user("go"),
            assistant(
                Some("let me check"),
                Some(vec![call("call-1", "bash", r#"{"command":"ls"}"#)]),
            ),
            Message::tool("call-1", "file.txt"),
        ];
        let prepared = provider(None).prepare(&messages, Phase::Code);

        assert_eq!(
            prepared.outgoing.body["input"],
            json!([
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": "let me check"},
                {
                    "type": "function_call",
                    "call_id": "call-1",
                    "name": "bash",
                    "arguments": "{\"command\":\"ls\"}",
                },
                {"type": "function_call_output", "call_id": "call-1", "output": "file.txt"},
            ])
        );
    }

    /// A tool-only assistant turn carries no content item.
    #[test]
    fn projection_skips_blank_assistant_narration() {
        let messages = vec![assistant(
            Some("   "),
            Some(vec![call("call-1", "bash", "{}")]),
        )];
        let prepared = provider(None).prepare(&messages, Phase::Code);

        assert_eq!(
            prepared.outgoing.body["input"],
            json!([
                {"type": "function_call", "call_id": "call-1", "name": "bash", "arguments": "{}"},
            ])
        );
    }

    /// The narration is sent even when the turn also calls tools: the blank
    /// check only drops whitespace, never a real message.
    #[test]
    fn projection_sends_narration_alongside_calls() {
        let messages = vec![assistant(
            Some("working"),
            Some(vec![call("call-2", "bash", "{}")]),
        )];
        let prepared = provider(None).prepare(&messages, Phase::Code);

        assert_eq!(
            prepared.outgoing.body["input"],
            json!([
                {"role": "assistant", "content": "working"},
                {"type": "function_call", "call_id": "call-2", "name": "bash", "arguments": "{}"},
            ])
        );
    }

    /// Fields the responses wire does not model never leak into `input`.
    #[test]
    fn projection_never_sends_reasoning_content_or_extra() {
        let assistant = Message {
            role: Role::Assistant,
            content: Some("answer".to_string()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: Some("hidden chain of thought".to_string()),
            extra: serde_json::from_value(json!({"foo": "bar", "tool_call_id": "nope"})).unwrap(),
            usage: None,
            truncated: false,
            commentary: false,
        };
        let prepared = provider(None).prepare(&[assistant], Phase::Code);
        let serialized = serde_json::to_string(&prepared.outgoing.body["input"]).unwrap();

        assert!(
            !serialized.contains("hidden chain of thought"),
            "reasoning leaked: {serialized}"
        );
        assert!(!serialized.contains("foo"), "extra leaked: {serialized}");
        assert!(
            !serialized.contains("nope"),
            "stray id leaked: {serialized}"
        );
        assert_eq!(
            prepared.outgoing.body["input"],
            json!([{"role": "assistant", "content": "answer"}])
        );
    }

    /// Without a configured effort the body carries exactly `model`, `input`,
    /// `tools` and `store`, and no other key.
    #[test]
    fn prepare_emits_exactly_model_input_tools_and_store_without_effort() {
        let prepared = provider(None).prepare(&[Message::user("hi")], Phase::Code);
        let body = &prepared.outgoing.body;

        assert_eq!(body["model"], json!("test-model"));
        assert_eq!(body["store"], json!(false));
        assert!(body.get("reasoning").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("thinking").is_none());
        assert_eq!(body_keys(body), vec!["input", "model", "store", "tools"]);
    }

    /// A configured, non-`none` effort becomes a `reasoning` object -- and
    /// still adds no `temperature`, `top_p` or `thinking`.
    #[test]
    fn prepare_sends_reasoning_for_a_non_none_effort() {
        let prepared = provider(Some("high")).prepare(&[Message::user("hi")], Phase::Plan);
        let body = &prepared.outgoing.body;

        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert_eq!(
            body_keys(body),
            vec!["input", "model", "reasoning", "store", "tools"]
        );
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
        assert!(body.get("thinking").is_none());
    }

    /// `none`, in any case and around whitespace, means no `reasoning` key.
    #[test]
    fn prepare_omits_reasoning_for_the_none_effort_case_insensitively() {
        for effort in ["none", "NONE", "NoNe", " none ", "\tnone\n"] {
            let prepared = provider(Some(effort)).prepare(&[Message::user("hi")], Phase::Code);
            let body = &prepared.outgoing.body;

            assert!(body.get("reasoning").is_none(), "effort {effort:?}");
            assert_eq!(body_keys(body), vec!["input", "model", "store", "tools"]);
        }
    }

    /// Every tool is flat: four keys, no nested `function` object, and the
    /// parameters are the generated schema serialised straight through.
    #[test]
    fn prepare_emits_flat_tool_entries() {
        let prepared = provider(None).prepare(&[Message::user("hi")], Phase::Code);
        let tools = prepared.outgoing.body["tools"]
            .as_array()
            .expect("the tools are an array");

        let bash = &tools[0];
        assert_eq!(bash["type"], json!("function"));
        assert_eq!(bash["name"], json!("bash"));
        assert_eq!(bash["description"], json!("Runs a bash command."));
        assert!(bash.get("function").is_none());
        assert_eq!(bash.as_object().unwrap().len(), 4);
        assert_eq!(
            bash["parameters"],
            serde_json::to_value(&Tool::definitions(Phase::Code)[0].function.parameters).unwrap()
        );
    }

    /// The advertised names follow the phase, exactly as `Tool::definitions`
    /// builds them.
    #[test]
    fn prepare_advertises_the_phases_tools() {
        let prepared = provider(None).prepare(&[Message::user("hi")], Phase::Spec);
        let names: Vec<&str> = prepared.outgoing.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();

        assert_eq!(names, ["execute_script", "finish_spec"]);
    }

    /// The outgoing request carries the settings' URL, key and auth choice.
    #[test]
    fn prepare_carries_the_settings_transport() {
        let prepared = provider(None).prepare(&[Message::user("hi")], Phase::Code);

        assert_eq!(prepared.outgoing.url, "http://example.test/v1/responses");
        assert_eq!(prepared.outgoing.auth, Auth::Bearer("secret".to_string()));
    }

    /// `context_bytes` is exactly the encoded length of the projected input.
    #[test]
    fn context_bytes_matches_the_encoded_input() {
        let prepared =
            provider(None).prepare(&[Message::system("sys"), Message::user("hi")], Phase::Code);

        assert_eq!(
            prepared.context_bytes,
            serde_json::to_string(&prepared.outgoing.body["input"])
                .unwrap()
                .len()
        );
    }

    /// A `function_call` item becomes a tool call with `kind: "function"`.
    #[test]
    fn decode_maps_function_call_items_to_tool_calls() {
        let body = r#"{"output":[{"type":"function_call","call_id":"call-1","name":"bash","arguments":"{\"command\":\"ls\"}"}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(message.role, Role::Assistant);
        assert!(message.content.is_none());
        assert!(message.tool_call_id.is_none());
        assert!(message.reasoning_content.is_none());
        assert!(message.extra.is_empty());

        let calls = message.tool_calls.expect("the tool calls survive");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call-1");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "bash");
        assert_eq!(calls[0].function.arguments, r#"{"command":"ls"}"#);
    }

    /// A `message` item concatenates its `output_text` parts and ignores the
    /// other part types.
    #[test]
    fn decode_concatenates_output_text_parts_and_ignores_other_parts() {
        let body = r#"{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello, "},{"type":"refusal","refusal":"nope"},{"type":"output_text","text":"world"}]}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(message.content.as_deref(), Some("Hello, world"));
        assert!(message.tool_calls.is_none());
    }

    /// Text from several `message` items is concatenated too.
    #[test]
    fn decode_concatenates_text_across_message_items() {
        let body = r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"one"}]},{"type":"message","content":[{"type":"output_text","text":"two"}]}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(message.content.as_deref(), Some("onetwo"));
    }

    /// `reasoning` items and unknown item types carry nothing to replay.
    #[test]
    fn decode_ignores_reasoning_and_unknown_items() {
        let body = r#"{"output":[{"type":"reasoning","summary":[]},{"type":"web_search_call","id":"ws-1"},{"type":"message","content":[{"type":"output_text","text":"done"}]}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(message.content.as_deref(), Some("done"));
        assert!(message.tool_calls.is_none());
    }

    /// A text-only reply has content and no tool calls.
    #[test]
    fn decode_text_only_reply_has_content_and_no_tool_calls() {
        let body =
            r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(message.content.as_deref(), Some("hello"));
        assert!(message.tool_calls.is_none());
    }

    /// A call-only reply has tool calls and no content.
    #[test]
    fn decode_call_only_reply_has_tool_calls_and_no_content() {
        let body = r#"{"output":[{"type":"function_call","call_id":"call-1","name":"bash","arguments":"{}"}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert!(message.content.is_none());
        assert_eq!(message.tool_calls.expect("the tool calls survive").len(), 1);
    }

    /// Empty text is `content: None`, even when a call is present.
    #[test]
    fn decode_empty_text_gives_no_content() {
        let body = r#"{"output":[{"type":"message","content":[{"type":"output_text","text":""}]},{"type":"function_call","call_id":"call-1","name":"bash","arguments":"{}"}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert!(message.content.is_none());
        assert_eq!(message.tool_calls.expect("the tool calls survive").len(), 1);
    }

    /// An explicit empty assistant message item -- `type: message`,
    /// `role: assistant` and a present but empty `content` array -- is a
    /// complete, tool-free assistant turn rather than a malformed reply.
    #[test]
    fn when_decoding_given_empty_assistant_message_item_then_returns_tool_free_turn_end() {
        let body = r#"{"output":[{"type":"message","role":"assistant","content":[]}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(message.role, Role::Assistant);
        assert!(message.content.is_none(), "no text means no content");
        assert!(message.tool_calls.is_none(), "no calls means no tool calls");
        assert!(message.tool_call_id.is_none());
        assert!(message.reasoning_content.is_none());
        assert!(message.extra.is_empty());
        assert!(!message.truncated);

        // The same item stays a tool-free turn when reasoning items, which
        // carry nothing to replay, accompany it.
        let body = r#"{"output":[{"type":"reasoning","summary":[]},{"type":"message","role":"assistant","content":[]}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(message.role, Role::Assistant);
        assert!(message.content.is_none());
        assert!(message.tool_calls.is_none());
        assert!(!message.truncated);
    }

    /// Anything short of a usable assistant turn stays the one malformed
    /// diagnostic: an absent `output`, an empty array, an array carrying only
    /// items we do not recognize, and `message` items without the explicit
    /// assistant-with-empty-content shape.
    #[test]
    fn when_decoding_given_empty_missing_or_unrecognized_output_then_keeps_no_output_malformed_error()
     {
        for body in [
            r#"{"id":"resp_1"}"#,
            r#"{}"#,
            r#"{"output":null}"#,
            r#"{"output":[]}"#,
            r#"{"output":[{"type":"reasoning","summary":[]}]}"#,
            r#"{"output":[{"type":"web_search_call","id":"ws-1"}]}"#,
            r#"{"output":[{"type":"message","content":[]}]}"#,
            r#"{"output":[{"type":"message","role":"user","content":[]}]}"#,
            r#"{"output":[{"type":"message","role":"assistant"}]}"#,
        ] {
            match decode_error(&provider(None), raw(200, body)) {
                CallError::Malformed(message) => assert_eq!(
                    message, "the response carried no output items",
                    "body {body}"
                ),
                other => panic!("body {body}: expected a malformed error, got {}", other),
            }
        }
    }

    /// A non-2xx body with an `error` object reports that object's message.
    #[test]
    fn decode_maps_a_non_2xx_error_object_to_an_api_error() {
        let body = r#"{"error":{"message":"no such model"}}"#;
        match decode_error(&provider(None), raw(404, body)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 404);
                assert_eq!(message, "no such model");
            }
            other => panic!("expected an API error, got {}", other),
        }
    }

    /// A non-2xx body with no `error` object falls back to the raw body.
    #[test]
    fn decode_falls_back_to_the_raw_body_without_an_error_object() {
        let body = r#"{"detail":"bad request"}"#;
        match decode_error(&provider(None), raw(400, body)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 400);
                assert_eq!(message, body);
            }
            other => panic!("expected an API error, got {}", other),
        }
    }

    /// A 2xx body carrying an `error` object is still an API error.
    #[test]
    fn decode_treats_a_2xx_body_carrying_error_as_an_api_error() {
        let body = r#"{"error":{"message":"overloaded"},"output":[]}"#;
        match decode_error(&provider(None), raw(200, body)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 200);
                assert_eq!(message, "overloaded");
            }
            other => panic!("expected an API error, got {}", other),
        }
    }

    /// A body that is not JSON is a transport error naming the status.
    #[test]
    fn decode_rejects_a_non_json_body_as_a_transport_error() {
        match decode_error(&provider(None), raw(200, "not json")) {
            CallError::Transport(message) => assert!(
                message.starts_with("invalid JSON response (HTTP 200): "),
                "unexpected message: {message}"
            ),
            other => panic!("expected a transport error, got {}", other),
        }
    }

    /// JSON that is not an object is a transport error too.
    #[test]
    fn decode_rejects_json_that_is_not_an_object_as_a_transport_error() {
        for body in ["[]", "\"hello\"", "42", "null", "true"] {
            match decode_error(&provider(None), raw(200, body)) {
                CallError::Transport(message) => assert!(
                    message.starts_with("invalid JSON response (HTTP 200): "),
                    "body {body}: unexpected message: {message}"
                ),
                other => panic!("body {body}: expected a transport error, got {}", other),
            }
        }
    }

    /// A `function_call` with absent fields defaults each to the empty string
    /// rather than panicking.
    #[test]
    fn decode_defaults_degenerate_function_call_fields_to_the_empty_string() {
        let body = r#"{"output":[{"type":"function_call"}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        let calls = message.tool_calls.expect("the degenerate call survives");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "");
        assert_eq!(calls[0].function.arguments, "");
    }

    /// Non-string `function_call` fields are ignored the same way.
    #[test]
    fn decode_defaults_non_string_function_call_fields_to_the_empty_string() {
        let body =
            r#"{"output":[{"type":"function_call","call_id":7,"name":null,"arguments":[]}]}"#;
        let message = decoded(&provider(None), raw(200, body));

        let calls = message.tool_calls.expect("the degenerate call survives");
        assert_eq!(calls[0].id, "");
        assert_eq!(calls[0].function.name, "");
        assert_eq!(calls[0].function.arguments, "");
    }

    /// The exact `incomplete` / `max_output_tokens` pair marks the assistant
    /// message truncated while every usable output it carried survives: text
    /// only, a valid function call only, and both together.
    #[test]
    fn when_output_is_limited_given_exact_metadata_and_usable_text_or_calls_then_outputs_are_preserved()
     {
        let text_only = r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"a partial answer"}]}]}"#;
        let message = decoded(&provider(None), raw(200, text_only));

        assert!(
            message.truncated,
            "an exact limit signal must mark the message truncated"
        );
        assert_eq!(message.role, Role::Assistant);
        assert_eq!(message.content.as_deref(), Some("a partial answer"));
        assert!(message.tool_calls.is_none());

        let call_only = r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"function_call","call_id":"call-1","name":"bash","arguments":"{\"command\":\"ls\"}"}]}"#;
        let message = decoded(&provider(None), raw(200, call_only));

        assert!(
            message.truncated,
            "a call-only limit signal must mark the message truncated"
        );
        assert_eq!(message.role, Role::Assistant);
        assert!(message.content.is_none());
        let calls = message.tool_calls.expect("the tool calls survive");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call-1");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "bash");
        assert_eq!(calls[0].function.arguments, r#"{"command":"ls"}"#);

        let both = r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"calling a tool"}]},{"type":"function_call","call_id":"call-2","name":"bash","arguments":"{\"command\":\"pwd\"}"}]}"#;
        let message = decoded(&provider(None), raw(200, both));

        assert!(
            message.truncated,
            "a text-and-call limit signal must mark the message truncated"
        );
        assert_eq!(message.role, Role::Assistant);
        assert_eq!(message.content.as_deref(), Some("calling a tool"));
        let calls = message.tool_calls.expect("the tool calls survive");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call-2");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "bash");
        assert_eq!(calls[0].function.arguments, r#"{"command":"pwd"}"#);
    }

    /// The exact limit pair is the only case that permits a marked assistant
    /// turn with nothing to replay: an absent, null or empty `output` and an
    /// array carrying no usable text or call all decode to an empty truncated
    /// assistant message instead of the ordinary no-output error.
    #[test]
    fn when_output_is_limited_given_missing_or_unusable_output_then_an_empty_assistant_message_is_returned()
     {
        for body in [
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":null}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"reasoning","summary":[]}]}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":""}]}]}"#,
        ] {
            let message = decoded(&provider(None), raw(200, body));

            assert!(message.truncated, "body {body}");
            assert_eq!(message.role, Role::Assistant, "body {body}");
            assert!(message.content.is_none(), "body {body}");
            assert!(message.tool_calls.is_none(), "body {body}");
            assert!(message.tool_call_id.is_none(), "body {body}");
            assert!(message.reasoning_content.is_none(), "body {body}");
            assert!(message.extra.is_empty(), "body {body}");
        }
    }

    /// Anything short of the exact pair -- a missing or null field, a
    /// differently shaped value, or a nonmatching status or reason -- is
    /// ordinary metadata: the output still decodes and is never truncated.
    #[test]
    fn when_metadata_is_not_the_exact_pair_given_ordinary_output_then_message_is_not_truncated() {
        let metadata = |meta: &str| {
            format!(
                r#"{{{meta}"output":[{{"type":"message","content":[{{"type":"output_text","text":"hello"}}]}}]}}"#
            )
        };

        for meta in [
            "",
            r#""status":null,"incomplete_details":null,"#,
            r#""status":"incomplete","#,
            r#""incomplete_details":{"reason":"max_output_tokens"},"#,
            r#""status":"complete","incomplete_details":{"reason":"max_output_tokens"},"#,
            r#""status":"in_progress","incomplete_details":{"reason":"max_output_tokens"},"#,
            r#""status":"incomplete","incomplete_details":{"reason":"content_filter"},"#,
            r#""status":"incomplete","incomplete_details":{},"#,
            r#""status":"incomplete","incomplete_details":{"reason":null},"#,
            r#""status":"incomplete","incomplete_details":{"reason":"MAX_OUTPUT_TOKENS"},"#,
            r#""status":"incomplete","incomplete_details":"max_output_tokens","#,
            r#""status":"incomplete","incomplete_details":["max_output_tokens"],"#,
            r#""status":"incomplete","incomplete_details":7,"#,
            r#""status":"incomplete","incomplete_details":{"reason":{"value":"max_output_tokens"}},"#,
            r#""status":["incomplete"],"incomplete_details":{"reason":"max_output_tokens"},"#,
            r#""status":7,"incomplete_details":{"reason":"max_output_tokens"},"#,
            r#""status":" incomplete","incomplete_details":{"reason":"max_output_tokens"},"#,
        ] {
            let message = decoded(&provider(None), raw(200, &metadata(meta)));

            assert!(!message.truncated, "unexpected truncation for {meta:?}");
            assert_eq!(message.role, Role::Assistant, "meta {meta:?}");
            assert_eq!(message.content.as_deref(), Some("hello"), "meta {meta:?}");
            assert!(message.tool_calls.is_none(), "meta {meta:?}");
        }
    }

    /// Truncation metadata never rescues a body that was already unreadable:
    /// malformed envelopes and output shapes stay transport errors, and a
    /// missing or unusable output without the exact pair stays the ordinary
    /// no-output error.
    #[test]
    fn when_output_is_malformed_given_truncation_metadata_then_existing_malformed_errors_are_preserved()
     {
        for body in [
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":"nope"}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":{}}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":7}"#,
        ] {
            match decode_error(&provider(None), raw(200, body)) {
                CallError::Transport(message) => assert!(
                    message.starts_with("invalid JSON response (HTTP 200): "),
                    "body {body}: unexpected message: {message}"
                ),
                other => panic!("body {body}: expected a transport error, got {}", other),
            }
        }

        for body in [
            r#"{"id":"resp_1"}"#,
            r#"{"status":"completed"}"#,
            r#"{"status":"incomplete"}"#,
            r#"{"incomplete_details":{"reason":"max_output_tokens"}}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}"#,
            r#"{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}"#,
            r#"{"status":"completed","output":[{"type":"reasoning","summary":[]}]}"#,
        ] {
            match decode_error(&provider(None), raw(200, body)) {
                CallError::Malformed(message) => {
                    assert_eq!(
                        message, "the response carried no output items",
                        "body {body}"
                    );
                }
                other => panic!("body {body}: expected a malformed error, got {}", other),
            }
        }

        match decode_error(
            &provider(None),
            raw(
                200,
                r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}"#,
            ),
        ) {
            CallError::Transport(message) => assert!(
                message.starts_with("invalid JSON response (HTTP 200): "),
                "unexpected message: {message}"
            ),
            other => panic!("expected a transport error, got {}", other),
        }
    }

    /// A rejected call keeps its API error classification and message even when
    /// the payload also carries the exact limit metadata, and a 2xx body
    /// carrying an error object is still an API error.
    #[test]
    fn when_provider_rejects_given_unauthorized_or_forbidden_responses_with_truncation_metadata_then_api_errors_are_preserved()
     {
        for (status, expected_message) in [(401, "invalid api key"), (403, "forbidden")] {
            let body = format!(
                r#"{{"status":"incomplete","incomplete_details":{{"reason":"max_output_tokens"}},"error":{{"message":"{expected_message}"}}}}"#
            );

            match decode_error(&provider(None), raw(status, &body)) {
                CallError::Api {
                    status: reported_status,
                    message: reported_message,
                } => {
                    assert_eq!(reported_status, status);
                    assert_eq!(reported_message, expected_message);
                }
                other => panic!("expected an API error for {status}, got {}", other),
            }
        }

        let unauthorized =
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}"#;
        match decode_error(&provider(None), raw(401, unauthorized)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 401);
                assert_eq!(message, unauthorized);
            }
            other => panic!("expected an API error, got {}", other),
        }

        let overloaded = r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"error":{"message":"overloaded"}}"#;
        match decode_error(&provider(None), raw(200, overloaded)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 200);
                assert_eq!(message, "overloaded");
            }
            other => panic!("expected an API error, got {}", other),
        }
    }

    /// Core entry-point behavior: every counter a Responses API provider
    /// reports maps independently onto the shared usage type.
    #[test]
    fn when_decoding_given_responses_usage_then_maps_all_reported_counters() {
        let body = r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]}],"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":3},"output_tokens":4,"output_tokens_details":{"reasoning_tokens":2}}}"#;
        let message = decoded(&provider(None), raw(200, body));

        assert_eq!(
            message.usage,
            Some(TokenUsage {
                input_tokens: 10,
                cached_input_tokens: 3,
                output_tokens: 4,
                reasoning_tokens: 2,
            })
        );
        assert_eq!(message.role, Role::Assistant);
        assert_eq!(message.content.as_deref(), Some("hello"));
        assert!(!message.truncated);
    }

    /// Edge-case table: a usage payload that is absent, null, wrongly shaped,
    /// negative, fractional, or otherwise non-numeric never fails an otherwise
    /// valid response. Valid counters survive independently; a recognized zero
    /// counts as valid; no valid counter means no usage at all.
    #[test]
    fn when_decoding_given_missing_or_malformed_usage_counters_then_keeps_valid_output_and_uses_only_valid_counts()
     {
        let zero = TokenUsage {
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
        };
        let cases: [(&str, Option<&str>, Option<TokenUsage>); 18] = [
            ("absent usage", None, None),
            ("null usage", Some("null"), None),
            ("numeric usage", Some("7"), None),
            ("array usage", Some("[]"), None),
            ("string usage", Some(r#""10""#), None),
            ("empty usage object", Some("{}"), None),
            ("negative counter", Some(r#"{"input_tokens":-1}"#), None),
            ("fractional counter", Some(r#"{"input_tokens":10.5}"#), None),
            ("string counter", Some(r#"{"input_tokens":"10"}"#), None),
            ("null counter", Some(r#"{"input_tokens":null}"#), None),
            (
                "non-object input details",
                Some(r#"{"input_tokens":5,"input_tokens_details":7}"#),
                Some(TokenUsage {
                    input_tokens: 5,
                    cached_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                }),
            ),
            (
                "non-object output details",
                Some(r#"{"output_tokens":6,"output_tokens_details":[]}"#),
                Some(TokenUsage {
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    output_tokens: 6,
                    reasoning_tokens: 0,
                }),
            ),
            (
                "all counters invalid",
                Some(
                    r#"{"input_tokens":-10,"output_tokens":-4.5,"input_tokens_details":{"cached_tokens":"3"},"output_tokens_details":{"reasoning_tokens":2.5}}"#,
                ),
                None,
            ),
            (
                "valid zero input",
                Some(r#"{"input_tokens":0}"#),
                Some(zero),
            ),
            (
                "valid zero nested counters",
                Some(
                    r#"{"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}"#,
                ),
                Some(zero),
            ),
            (
                "one valid counter",
                Some(
                    r#"{"input_tokens":-1,"output_tokens":4,"input_tokens_details":{"cached_tokens":null}}"#,
                ),
                Some(TokenUsage {
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    output_tokens: 4,
                    reasoning_tokens: 0,
                }),
            ),
            (
                "valid and invalid counters together",
                Some(
                    r#"{"input_tokens":10,"output_tokens":"4","input_tokens_details":{"cached_tokens":-3},"output_tokens_details":{"reasoning_tokens":2.5}}"#,
                ),
                Some(TokenUsage {
                    input_tokens: 10,
                    cached_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                }),
            ),
            (
                "maximum counter",
                Some(r#"{"input_tokens":18446744073709551615}"#),
                Some(TokenUsage {
                    input_tokens: u64::MAX,
                    cached_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                }),
            ),
        ];

        for (case, usage, expected) in cases {
            let body = match usage {
                Some(usage) => format!(
                    r#"{{"output":[{{"type":"message","content":[{{"type":"output_text","text":"hello"}}]}}],"usage":{usage}}}"#
                ),
                None => {
                    r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]}]}"#
                        .to_string()
                }
            };
            let message = decoded(&provider(None), raw(200, &body));

            assert_eq!(message.role, Role::Assistant, "case {case}");
            assert_eq!(message.content.as_deref(), Some("hello"), "case {case}");
            assert!(!message.truncated, "case {case}");
            assert_eq!(message.usage, expected, "case {case}");
        }
    }

    /// Contract and invariant: the nested cached and reasoning counters are
    /// already included in their parent totals, so they are never added to
    /// them a second time.
    #[test]
    fn when_decoding_given_usage_details_then_does_not_add_cached_or_reasoning_counts_to_totals() {
        let body = r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]}],"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":40},"output_tokens":50,"output_tokens_details":{"reasoning_tokens":20}}}"#;
        let message = decoded(&provider(None), raw(200, body));

        let usage = message.usage.expect("the reported usage survives");
        assert_eq!(
            usage.input_tokens, 100,
            "cached input tokens stay a subset of the input total"
        );
        assert_eq!(usage.cached_input_tokens, 40);
        assert_eq!(
            usage.output_tokens, 50,
            "reasoning tokens stay a subset of the output total"
        );
        assert_eq!(usage.reasoning_tokens, 20);
    }

    /// Regression: the exact incomplete/max-output-token signal accepts an
    /// absent or empty output as a truncated assistant turn and retains the
    /// valid usage the same body reports.
    #[test]
    fn when_decoding_given_exact_max_output_signal_with_valid_usage_then_retains_usage_for_empty_output()
     {
        let usage = r#""usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":3},"output_tokens":4,"output_tokens_details":{"reasoning_tokens":2}}"#;
        let expected = Some(TokenUsage {
            input_tokens: 10,
            cached_input_tokens: 3,
            output_tokens: 4,
            reasoning_tokens: 2,
        });

        for body in [
            format!(
                r#"{{"status":"incomplete","incomplete_details":{{"reason":"max_output_tokens"}},{usage}}}"#
            ),
            format!(
                r#"{{"status":"incomplete","incomplete_details":{{"reason":"max_output_tokens"}},"output":null,{usage}}}"#
            ),
            format!(
                r#"{{"status":"incomplete","incomplete_details":{{"reason":"max_output_tokens"}},"output":[],{usage}}}"#
            ),
            format!(
                r#"{{"status":"incomplete","incomplete_details":{{"reason":"max_output_tokens"}},"output":[{{"type":"message","content":[{{"type":"output_text","text":""}}]}}],{usage}}}"#
            ),
        ] {
            let message = decoded(&provider(None), raw(200, &body));

            assert!(message.truncated, "body {body}");
            assert_eq!(message.role, Role::Assistant, "body {body}");
            assert!(message.content.is_none(), "body {body}");
            assert!(message.tool_calls.is_none(), "body {body}");
            assert_eq!(message.usage, expected, "body {body}");
        }
    }

    /// Regression: a rejected status, a 2xx error object, and every existing
    /// no-output error keep their classification and message even when the body
    /// carries a valid usage object.
    #[test]
    fn when_receiving_given_non_success_or_existing_no_output_error_with_valid_usage_then_returns_the_existing_error()
     {
        let usage = r#""usage":{"input_tokens":10,"output_tokens":4}"#;

        let with_error_object = format!(r#"{{"error":{{"message":"overloaded"}},{usage}}}"#);
        match decode_error(&provider(None), raw(503, &with_error_object)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 503);
                assert_eq!(message, "overloaded");
            }
            other => panic!("expected an API error, got {}", other),
        }

        let without_error_object = format!(r#"{{"detail":"bad request",{usage}}}"#);
        match decode_error(&provider(None), raw(400, &without_error_object)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 400);
                assert_eq!(message, without_error_object);
            }
            other => panic!("expected an API error, got {}", other),
        }

        let overloaded = format!(r#"{{"error":{{"message":"overloaded"}},"output":[],{usage}}}"#);
        match decode_error(&provider(None), raw(200, &overloaded)) {
            CallError::Api { status, message } => {
                assert_eq!(status, 200);
                assert_eq!(message, "overloaded");
            }
            other => panic!("expected an API error, got {}", other),
        }

        for body in [
            format!(r#"{{"id":"resp_1",{usage}}}"#),
            format!(r#"{{"output":[],{usage}}}"#),
            format!(r#"{{"output":[{{"type":"reasoning","summary":[]}}],{usage}}}"#),
            format!(r#"{{"status":"completed",{usage}}}"#),
        ] {
            match decode_error(&provider(None), raw(200, &body)) {
                CallError::Malformed(message) => assert_eq!(
                    message, "the response carried no output items",
                    "body {body}"
                ),
                other => panic!("body {body}: expected a malformed error, got {}", other),
            }
        }

        for body in ["not json", "[]"] {
            match decode_error(&provider(None), raw(200, body)) {
                CallError::Transport(message) => assert!(
                    message.starts_with("invalid JSON response (HTTP 200): "),
                    "body {body}: unexpected message: {message}"
                ),
                other => panic!("body {body}: expected a transport error, got {}", other),
            }
        }
    }

    /// The provider's name is stable and used by the factory.
    #[test]
    fn the_provider_names_the_responses_provider() {
        assert_eq!(provider(Some("high")).name(), "responses");
    }

    /// Only an output whose message items all carry exact `"commentary"` phase
    /// metadata marks `Message::commentary`, and that internal flag never leaks
    /// onto `extra` or `input`.
    #[test]
    fn when_decoding_given_commentary_or_final_message_phases_then_flags_only_commentary_turns() {
        let pure_commentary = r#"{"output":[{"type":"reasoning","summary":[]},{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Recon complete."}]}]}"#;
        let commentary_msg = decoded(&provider(None), raw(200, pure_commentary));
        assert!(commentary_msg.commentary);
        assert_eq!(commentary_msg.content.as_deref(), Some("Recon complete."));
        assert!(commentary_msg.extra.is_empty());

        let reprojected = provider(None).prepare(&[commentary_msg], Phase::Plan);
        assert_eq!(
            reprojected.outgoing.body["input"],
            json!([{"role": "assistant", "content": "Recon complete."}])
        );

        for non_commentary in [
            r#"{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}"#,
            r#"{"output":[{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"done"}]}]}"#,
            r#"{"output":[{"type":"message","role":"assistant","phase":"COMMENTARY","content":[{"type":"output_text","text":"done"}]}]}"#,
            r#"{"output":[{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"step"}]},{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"done"}]}]}"#,
            r#"{"output":[{"type":"function_call","call_id":"call-1","name":"bash","arguments":"{}"}]}"#,
        ] {
            let msg = decoded(&provider(None), raw(200, non_commentary));
            assert!(!msg.commentary, "body {non_commentary}");
        }
    }
}
