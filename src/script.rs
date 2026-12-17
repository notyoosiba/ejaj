//! In-process JavaScript execution engine (`execute_script`) backed by QuickJS.
//!
//! All `rquickjs` types stay inside this module. The rest of the crate talks to
//! [`ScriptEngine`] using [`Capabilities`] and plain Rust strings, keeping the
//! agent loop and transport synchronous and decoupled from the JS runtime.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rquickjs::prelude::{Opt, Rest};
use rquickjs::{
    CatchResultExt, CaughtError, Context, Ctx, Error as JsError, Exception, Function, IntoJs,
    Object, Runtime, Value,
};

use crate::llm::decisions::{DecisionAnswer, DecisionHandle, DecisionQuestion, DecisionResponse};
use crate::tools::Phase;

/// Maximum heap memory a single script execution may allocate (32 MiB).
pub const MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;

/// Maximum wall-clock time a single script execution may run (10 seconds).
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(10);

/// Maximum UTF-8 byte length of the output returned to the model (16 KiB).
pub const OUTPUT_LIMIT_BYTES: usize = 16 * 1024;

/// Maximum UTF-8 byte length of the JavaScript source code accepted (256 KiB).
pub const SOURCE_LIMIT_BYTES: usize = 256 * 1024;

/// Maximum number of match records `tools.grep` materializes and returns (1,000).
pub const GREP_MATCH_LIMIT: usize = 1_000;

/// Maximum UTF-8 bytes retained for one matched `tools.grep` line (2,000).
pub const GREP_LINE_MAX_BYTES: usize = 2_000;

/// Maximum UTF-8 byte length of one state item handed to `tools.decide`
/// (32 KiB).
pub const DECIDE_STATE_ITEM_LIMIT_BYTES: usize = 32 * 1024;

/// Maximum number of `tools.decide` calls one script run may make (4).
pub const DECIDE_CALL_LIMIT_PER_RUN: usize = 4;

/// Per-phase capability set and root directory confinement for [`ScriptEngine`].
///
/// `Phase::Code` receives all six bindings (`read`, `write`, `replace`, `list`,
/// `grep`, `diff`); every other phase (`Phase::Plan`, `Phase::Spec`,
/// `Phase::Tickets`, `Phase::Summary`) receives only the read-only bindings
/// (`read`, `list`, `grep`, `diff`), making their read-only contract true by
/// construction. `Phase::Diagnose` alone additionally carries
/// [`artifact_access`](Self::artifact_access), a non-writable flag scoping its
/// read-only bindings to the run artifacts it is meant to inspect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// The project root to which every filesystem and git operation is confined.
    pub root: PathBuf,
    /// Whether mutating filesystem bindings (`write`, `replace`) are exposed.
    pub writable: bool,
    /// Whether the read-only bindings may reach the run's artifacts. Granted to
    /// `Phase::Diagnose` only; never implies write access.
    pub artifact_access: bool,
    /// The decision runner behind `tools.decide`, when this run is allowed to
    /// ask for decisions. `None` keeps `decide` out of the `tools` object
    /// entirely, so capabilities without a handle expose exactly the bindings
    /// they exposed before decision support existed.
    pub decision_handle: Option<crate::llm::decisions::DecisionHandle>,
}

impl Capabilities {
    /// Capabilities for `phase`, rooted at the current working directory.
    pub fn for_phase(phase: Phase) -> Self {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            root,
            writable: matches!(phase, Phase::Code),
            artifact_access: matches!(phase, Phase::Diagnose),
            decision_handle: None,
        }
    }

    /// Read-only capabilities (`read`, `list`, `grep`) rooted at `root`.
    pub fn read_only(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            writable: false,
            artifact_access: false,
            decision_handle: None,
        }
    }

    /// Read-write capabilities (`read`, `write`, `replace`, `list`, `grep`)
    /// rooted at `root`.
    pub fn read_write(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            writable: true,
            artifact_access: false,
            decision_handle: None,
        }
    }

    /// Override the root directory while preserving the phase's write and
    /// artifact-access capabilities.
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    /// Grant or revoke artifact access without changing the write capability or
    /// the root. Used by tests to exercise both directions of the flag.
    pub fn with_artifact_access(mut self, enabled: bool) -> Self {
        self.artifact_access = enabled;
        self
    }

    /// Attach or clear the decision handle. `Some` exposes `tools.decide`,
    /// `None` removes it, and every other capability field -- root, write
    /// access and artifact access -- is left untouched in both directions.
    pub fn with_decision_handle(
        mut self,
        handle: Option<crate::llm::decisions::DecisionHandle>,
    ) -> Self {
        self.decision_handle = handle;
        self
    }
}

/// Synchronous facade over the script execution engine.
///
/// The crate talks to the engine through this trait in terms of
/// [`Capabilities`] and plain Rust strings; [`QuickJsEngine`] is the only
/// implementation and the only runtime the tools ever dispatch to.
pub trait ScriptEngine {
    /// Run `code` in a fresh sandbox configured with `caps`.
    fn run(&self, code: &str, caps: &Capabilities) -> Result<String, String>;
}

/// Ephemeral QuickJS engine: every [`ScriptEngine::run`] call creates a fresh
/// `Runtime` and `Context` so no global state survives across calls.
#[derive(Debug, Clone)]
pub struct QuickJsEngine {
    deadline: Duration,
    memory_limit: usize,
    output_limit: usize,
    source_limit: usize,
}

impl Default for QuickJsEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickJsEngine {
    /// A QuickJS engine configured with the production resource limits.
    pub const fn new() -> Self {
        Self {
            deadline: DEFAULT_DEADLINE,
            memory_limit: MEMORY_LIMIT_BYTES,
            output_limit: OUTPUT_LIMIT_BYTES,
            source_limit: SOURCE_LIMIT_BYTES,
        }
    }

    /// Override the wall-clock deadline (used by unit tests to verify timeout
    /// enforcement without waiting the full 10 seconds).
    pub const fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Override the memory limit in bytes.
    pub const fn with_memory_limit(mut self, memory_limit: usize) -> Self {
        self.memory_limit = memory_limit;
        self
    }

    /// Override the output cap in bytes.
    pub const fn with_output_limit(mut self, output_limit: usize) -> Self {
        self.output_limit = output_limit;
        self
    }

    /// Override the source cap in bytes.
    pub const fn with_source_limit(mut self, source_limit: usize) -> Self {
        self.source_limit = source_limit;
        self
    }
}

/// Ensure every script error is wrapped in the self-correcting `[ERROR: ...]`
/// shape expected by the model and the agent loop.
pub fn format_script_error(detail: impl AsRef<str>) -> String {
    let text = detail.as_ref();
    if text.starts_with("[ERROR:") {
        text.to_string()
    } else {
        format!("[ERROR: execute_script failed]\n{text}")
    }
}

/// Truncate script output at `limit` bytes on a UTF-8 character boundary,
/// appending a marker that names the limit, the exact number of source bytes
/// the model did not see, and the JavaScript-side filtering advice. The whole
/// returned value -- content and marker together -- is never longer than
/// `limit` bytes.
pub fn cap_script_output(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }

    let mut keep = limit.min(text.len());
    loop {
        let end = floor_char_boundary(&text, keep);
        let omitted = text.len() - end;
        let marker = format!(
            "\n[script output truncated to {limit} bytes; {omitted} bytes omitted; filter \
             results in JavaScript so the returned value stays small]"
        );
        if end + marker.len() <= limit {
            let mut output = String::with_capacity(end + marker.len());
            output.push_str(&text[..end]);
            output.push_str(&marker);
            return output;
        }

        if end == 0 {
            // The cap is too small even for the marker on its own. Stay bounded
            // and keep whatever content fits, rather than returning a value
            // over the cap.
            return text[..floor_char_boundary(&text, limit)].to_string();
        }

        let excess = (end + marker.len()).saturating_sub(limit);
        keep = end.saturating_sub(excess.max(1));
    }
}

/// The largest index at or below `index` that is a UTF-8 character boundary.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

impl ScriptEngine for QuickJsEngine {
    fn run(&self, code: &str, caps: &Capabilities) -> Result<String, String> {
        if code.len() > self.source_limit {
            return Err(format_script_error(format!(
                "script source is {} bytes, which exceeds the {}-byte source limit",
                code.len(),
                self.source_limit
            )));
        }

        let runtime = Runtime::new().map_err(|e| {
            format_script_error(format!("failed to initialize QuickJS runtime: {e}"))
        })?;
        runtime.set_memory_limit(self.memory_limit);

        // Per-run cells shared with the tool bindings: the accumulated host-I/O
        // deadline offset and the number of decide calls made so far. Both
        // start at zero for every fresh run.
        let host_io_offset: Arc<Mutex<Duration>> = Arc::new(Mutex::new(Duration::ZERO));
        let decide_calls: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));

        // The interrupt handler charges host-I/O time against the wall-clock
        // deadline: it starts from this run's start instant, adds the base
        // deadline and the host time already spent in decide calls. The lock
        // is held only for the comparison, and a poisoned lock counts as zero
        // so the handler itself never panics.
        let timed_out = Arc::new(AtomicBool::new(false));
        let timed_out_flag = Arc::clone(&timed_out);
        let start = Instant::now();
        let base_deadline = self.deadline;
        let interrupt_offset = Arc::clone(&host_io_offset);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let offset = interrupt_offset
                .lock()
                .map(|offset| *offset)
                .unwrap_or(Duration::ZERO);
            if Instant::now() >= start + base_deadline + offset {
                timed_out_flag.store(true, Ordering::Relaxed);
                true
            } else {
                false
            }
        })));

        let context = Context::full(&runtime).map_err(|e| {
            format_script_error(format!("failed to initialize QuickJS context: {e}"))
        })?;

        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let raw_output = context.with(|ctx| -> Result<String, String> {
            install_console(&ctx, Arc::clone(&logs))
                .map_err(|e| format_script_error(format!("failed to install console: {e}")))?;
            install_tools(&ctx, caps, decide_calls, host_io_offset)
                .map_err(|e| format_script_error(format!("failed to install tools: {e}")))?;

            let value = evaluate_script(&ctx, code, &timed_out, self.deadline, self.memory_limit)?;

            if !value.is_undefined() {
                if let Some(s) = value.as_string() {
                    let rendered = s.to_string().map_err(|e| {
                        format_script_error(format!("failed to decode string output: {e}"))
                    })?;
                    return Ok(rendered);
                }
                match ctx.json_stringify(value).catch(&ctx) {
                    Ok(Some(json)) => {
                        let rendered = json.to_string().map_err(|e| {
                            format_script_error(format!("failed to decode JSON output: {e}"))
                        })?;
                        return Ok(rendered);
                    }
                    Ok(None) => {}
                    Err(caught) => {
                        return Err(format_caught_error(
                            caught,
                            &timed_out,
                            self.deadline,
                            self.memory_limit,
                        ));
                    }
                }
            }

            let captured = logs.lock().unwrap().join("\n");
            Ok(captured)
        })?;

        Ok(cap_script_output(raw_output, self.output_limit))
    }
}

/// Evaluate `code`. Plain script evaluation runs first so expression-terminated
/// scripts return their completion value; if parsing fails because the script
/// uses a top-level `return` statement, the source is evaluated inside a
/// function body instead. Because a `SyntaxError` occurs during parsing, no
/// side effects have run before the fallback.
fn evaluate_script<'js>(
    ctx: &Ctx<'js>,
    code: &str,
    timed_out: &AtomicBool,
    deadline: Duration,
    memory_limit: usize,
) -> Result<Value<'js>, String> {
    match ctx.eval::<Value<'js>, _>(code).catch(ctx) {
        Ok(value) => Ok(value),
        Err(caught) => {
            if is_top_level_return_syntax_error(&caught) {
                let wrapped = format!("(function() {{\n{code}\n}})()");
                return ctx
                    .eval::<Value<'js>, _>(wrapped)
                    .catch(ctx)
                    .map_err(|err| format_caught_error(err, timed_out, deadline, memory_limit));
            }
            Err(format_caught_error(
                caught,
                timed_out,
                deadline,
                memory_limit,
            ))
        }
    }
}

/// Whether `caught` is a parse-time `SyntaxError` caused by a top-level
/// `return` statement outside a function body.
fn is_top_level_return_syntax_error(caught: &CaughtError<'_>) -> bool {
    match caught {
        CaughtError::Exception(ex) => {
            let text = ex.to_string();
            text.contains("return not in a function")
        }
        _ => false,
    }
}

/// Convert a QuickJS [`CaughtError`] into a self-correcting `[ERROR: ...]`
/// message, distinguishing deadline interrupts and memory-limit breaches from
/// ordinary runtime exceptions.
fn format_caught_error(
    caught: CaughtError<'_>,
    timed_out: &AtomicBool,
    deadline: Duration,
    memory_limit: usize,
) -> String {
    if timed_out.load(Ordering::Relaxed) {
        return format_script_error(format!(
            "script exceeded the {:?} wall-clock deadline",
            deadline
        ));
    }

    match caught {
        CaughtError::Error(JsError::Allocation) => format_script_error(format!(
            "script exceeded the {memory_limit}-byte memory limit"
        )),
        CaughtError::Exception(ex) => {
            let text = ex.to_string();
            if text.contains("out of memory") {
                return format_script_error(format!(
                    "script exceeded the {memory_limit}-byte memory limit"
                ));
            }
            format_script_error(text)
        }
        CaughtError::Error(err) => format_script_error(err.to_string()),
        CaughtError::Value(val) => format_script_error(format!("uncaught value: {val:?}")),
    }
}

/// Install `console.log` (plus `info`, `warn`, `error`) backed by `logs`.
fn install_console<'js>(ctx: &Ctx<'js>, logs: Arc<Mutex<Vec<String>>>) -> rquickjs::Result<()> {
    let log_fn = Function::new(
        ctx.clone(),
        move |args: Rest<Value<'_>>| -> rquickjs::Result<()> {
            let mut parts = Vec::with_capacity(args.0.len());
            for arg in args.0 {
                parts.push(format_console_value(&arg));
            }
            logs.lock().unwrap().push(parts.join(" "));
            Ok(())
        },
    )?;

    let console = Object::new(ctx.clone())?;
    console.set("log", log_fn.clone())?;
    console.set("info", log_fn.clone())?;
    console.set("warn", log_fn.clone())?;
    console.set("error", log_fn)?;
    ctx.globals().set("console", console)?;
    Ok(())
}

/// Render a single value passed to `console.log` into text: strings as-is,
/// `undefined` as `"undefined"`, and structured values via `JSON.stringify`.
fn format_console_value<'js>(val: &Value<'js>) -> String {
    if let Some(s) = val.as_string()
        && let Ok(rust_str) = s.to_string()
    {
        return rust_str;
    }
    if val.is_undefined() {
        return "undefined".to_string();
    }
    if val.is_null() {
        return "null".to_string();
    }
    let ctx = val.ctx();
    if let Ok(Some(json)) = ctx.json_stringify(val.clone())
        && let Ok(s) = json.to_string()
    {
        return s;
    }
    format!("{val:?}")
}

/// One match entry returned by `tools.grep`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GrepMatch {
    path: String,
    line: usize,
    text: String,
}

impl<'js> IntoJs<'js> for GrepMatch {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let obj = Object::new(ctx.clone())?;
        obj.set("path", self.path)?;
        obj.set("line", self.line)?;
        obj.set("text", self.text)?;
        Ok(obj.into_value())
    }
}

/// Install the `tools` namespace on `globalThis` according to `caps`.
///
/// `tools.decide` is installed only when `caps` carries a decision handle;
/// without one the namespace is byte-for-byte the pre-decision binding set.
/// The per-run cells are threaded through so the binding can charge host-I/O
/// time and decide calls against this run's budget.
fn install_tools<'js>(
    ctx: &Ctx<'js>,
    caps: &Capabilities,
    decide_calls: Arc<Mutex<usize>>,
    host_io_offset: Arc<Mutex<Duration>>,
) -> rquickjs::Result<()> {
    let tools = Object::new(ctx.clone())?;

    let read_root = caps.root.clone();
    tools.set(
        "read",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>,
                  path: String,
                  start_line: Opt<Option<isize>>,
                  end_line: Opt<Option<isize>>|
                  -> rquickjs::Result<String> {
                let start_line = start_line.0.flatten();
                let end_line = end_line.0.flatten();
                host_read_range(&read_root, &path, start_line, end_line)
                    .map_err(|e| Exception::throw_message(&ctx, &e))
            },
        )?,
    )?;

    let list_root = caps.root.clone();
    let list_artifact_access = caps.artifact_access;
    tools.set(
        "list",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, glob: Opt<Option<String>>| -> rquickjs::Result<Vec<String>> {
                let glob = glob.0.flatten();
                host_list_with_access(&list_root, glob.as_deref(), list_artifact_access)
                    .map_err(|e| Exception::throw_message(&ctx, &e))
            },
        )?,
    )?;

    let grep_root = caps.root.clone();
    let grep_artifact_access = caps.artifact_access;
    tools.set(
        "grep",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>,
                  pattern: String,
                  glob: Opt<Option<String>>|
                  -> rquickjs::Result<Vec<GrepMatch>> {
                let glob = glob.0.flatten();
                host_grep_with_access(&grep_root, &pattern, glob.as_deref(), grep_artifact_access)
                    .map_err(|e| Exception::throw_message(&ctx, &e))
            },
        )?,
    )?;

    let diff_root = caps.root.clone();
    tools.set(
        "diff",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>, path: Opt<Option<String>>| -> rquickjs::Result<String> {
                let path = path.0.flatten();
                match path {
                    None => host_diff(&diff_root),
                    Some(path) => host_diff_scoped(&diff_root, Some(&path)),
                }
                .map_err(|e| Exception::throw_message(&ctx, &e))
            },
        )?,
    )?;

    if caps.writable {
        let write_root = caps.root.clone();
        tools.set(
            "write",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'_>, path: String, content: String| -> rquickjs::Result<()> {
                    host_write(&write_root, &path, &content)
                        .map_err(|e| Exception::throw_message(&ctx, &e))
                },
            )?,
        )?;

        let replace_root = caps.root.clone();
        tools.set(
            "replace",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'_>,
                      path: String,
                      old_text: String,
                      new_text: String|
                      -> rquickjs::Result<()> {
                    host_replace(&replace_root, &path, &old_text, &new_text)
                        .map_err(|e| Exception::throw_message(&ctx, &e))
                },
            )?,
        )?;
    }

    if let Some(decision_handle) = caps.decision_handle.clone() {
        let decide_calls = Arc::clone(&decide_calls);
        let host_io_offset = Arc::clone(&host_io_offset);
        tools.set(
            "decide",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>,
                      states: Value<'js>,
                      questions: Value<'js>|
                      -> rquickjs::Result<Value<'js>> {
                    // Charge the per-run call budget first: the fifth call is
                    // rejected before any other guardrail runs. Host-I/O
                    // accounting stays untouched by validation failures.
                    let call_count = {
                        let mut calls = decide_calls
                            .lock()
                            .expect("the decide call counter is never poisoned");
                        *calls += 1;
                        *calls
                    };
                    if call_count > DECIDE_CALL_LIMIT_PER_RUN {
                        return Err(Exception::throw_message(
                            &ctx,
                            &format!(
                                "tools.decide: at most {DECIDE_CALL_LIMIT_PER_RUN} decide calls are allowed in a single script run"
                            ),
                        ));
                    }
                    let parsed_states = parse_decide_states(&ctx, &states)
                        .map_err(|error| Exception::throw_message(&ctx, &error))?;
                    let parsed_questions = parse_decide_questions(&questions)
                        .map_err(|error| Exception::throw_message(&ctx, &error))?;
                    let results = host_decide(
                        &decision_handle,
                        &parsed_states,
                        &parsed_questions,
                        &host_io_offset,
                    );
                    let converted = convert_decide_results(&results, parsed_states.len());
                    let serialized = serde_json::to_string(&converted).map_err(|error| {
                        Exception::throw_message(
                            &ctx,
                            &format!(
                                "tools.decide: failed to encode the decision results: {error}"
                            ),
                        )
                    })?;
                    ctx.json_parse(serialized).map_err(|error| {
                        Exception::throw_message(
                            &ctx,
                            &format!(
                                "tools.decide: failed to convert the decision results to JavaScript: {error}"
                            ),
                        )
                    })
                },
            )?,
        )?;
    }

    ctx.globals().set("tools", tools)?;
    Ok(())
}

/// Run one decision batch, charging its host time to the run's deadline
/// offset. The runner's results are returned unchanged; only the measured
/// elapsed time is added, and only after the call has actually run.
fn host_decide(
    handle: &DecisionHandle,
    states: &[serde_json::Value],
    questions: &[DecisionQuestion],
    host_io_offset: &Arc<Mutex<Duration>>,
) -> Vec<Result<DecisionResponse, String>> {
    let started = Instant::now();
    let results = handle.decide_batch(states, questions);
    let elapsed = started.elapsed();
    if let Ok(mut offset) = host_io_offset.lock() {
        *offset += elapsed;
    }
    results
}

/// Parse and validate the "states" argument of "tools.decide".
///
/// The argument must be an array of 8..=64 JSON-serializable objects, each at
/// most DECIDE_STATE_ITEM_LIMIT_BYTES of serialized UTF-8. The states keep
/// their input order and reach the runner only after every item has passed.
fn parse_decide_states<'js>(
    ctx: &Ctx<'js>,
    states: &Value<'js>,
) -> Result<Vec<serde_json::Value>, String> {
    let Some(array) = states.as_array() else {
        return Err("tools.decide: states must be an array of state objects".to_string());
    };

    let count = array.len();
    if count < crate::llm::decisions::MIN_DECIDE_BATCH_ITEMS {
        return Err(format!(
            "tools.decide: batch must contain at least {} states (got {count}); inspect small candidate sets directly in JavaScript or with the existing read/search tools",
            crate::llm::decisions::MIN_DECIDE_BATCH_ITEMS
        ));
    }
    if count > crate::llm::decisions::MAX_DECIDE_BATCH_ITEMS {
        return Err(format!(
            "tools.decide: batch must contain at most {} states (got {count})",
            crate::llm::decisions::MAX_DECIDE_BATCH_ITEMS
        ));
    }

    let mut parsed = Vec::with_capacity(count);
    for index in 0..count {
        let item: Value<'_> = array
            .get(index)
            .map_err(|_| non_object_state_error(index))?;
        let Some(serialized) = ctx
            .json_stringify(item)
            .map_err(|_| non_object_state_error(index))?
        else {
            return Err(non_object_state_error(index));
        };
        let text = serialized
            .to_string()
            .map_err(|_| non_object_state_error(index))?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|_| non_object_state_error(index))?;
        if !value.is_object() {
            return Err(non_object_state_error(index));
        }
        let size = text.len();
        if size > DECIDE_STATE_ITEM_LIMIT_BYTES {
            return Err(format!(
                "tools.decide: state at index {index} is {size} bytes serialized, which exceeds the {DECIDE_STATE_ITEM_LIMIT_BYTES}-byte per-state limit"
            ));
        }
        parsed.push(value);
    }

    Ok(parsed)
}

/// The rejection shape for a state item that is not a serializable object.
fn non_object_state_error(index: usize) -> String {
    format!("tools.decide: state at index {index} must be a JSON-serializable object")
}

/// Parse and validate the "questions" argument of "tools.decide".
///
/// The argument must be a non-empty object whose keys are question ids and
/// whose values are one of the three question definitions. The rquickjs object
/// is iterated directly so the caller's key order reaches the runner unchanged.
fn parse_decide_questions(questions: &Value<'_>) -> Result<Vec<DecisionQuestion>, String> {
    const SHAPE: &str = "tools.decide: questions must be a non-empty object mapping question ids to question definitions";

    if questions.is_array() {
        return Err(SHAPE.to_string());
    }
    let Some(object) = questions.as_object() else {
        return Err(SHAPE.to_string());
    };
    if object.is_empty() {
        return Err(SHAPE.to_string());
    }

    let entries = object.props::<String, Value<'_>>();
    let mut parsed = Vec::new();
    for entry in entries {
        let (id, definition) = entry.map_err(|_| SHAPE.to_string())?;
        parsed.push(parse_decide_question(&id, &definition)?);
    }

    Ok(parsed)
}

/// Parse one question definition under its caller-supplied id.
fn parse_decide_question(id: &str, definition: &Value<'_>) -> Result<DecisionQuestion, String> {
    let invalid = || {
        format!(
            "tools.decide: question \"{id}\" must have type \"bool\", \"choice\", or \"score\" with its required fields"
        )
    };

    let Some(object) = definition.as_object() else {
        return Err(invalid());
    };
    let instructions = non_empty_string_field(object, "instructions").ok_or_else(invalid)?;
    let kind = string_field(object, "type").ok_or_else(invalid)?;

    match kind.as_str() {
        "bool" => {
            let true_criteria =
                non_empty_string_field(object, "true_criteria").ok_or_else(invalid)?;
            let false_criteria =
                non_empty_string_field(object, "false_criteria").ok_or_else(invalid)?;
            Ok(DecisionQuestion::Bool {
                name: id.to_string(),
                instructions,
                true_criteria,
                false_criteria,
            })
        }
        "choice" => {
            let choices_value = object
                .get::<_, Value<'_>>("choices")
                .map_err(|_| invalid())?;
            let Some(choices_object) = choices_value.as_object() else {
                return Err(invalid());
            };
            if choices_object.is_empty() {
                return Err(invalid());
            }
            let entries = choices_object.props::<String, Value<'_>>();
            let mut choices = Vec::new();
            for entry in entries {
                let (value, description) = entry.map_err(|_| invalid())?;
                let Some(description) = string_value(&description).filter(|text| !text.is_empty())
                else {
                    return Err(invalid());
                };
                choices.push((value, description));
            }
            Ok(DecisionQuestion::Choice {
                name: id.to_string(),
                instructions,
                choices,
            })
        }
        "score" => {
            let criteria_value = object
                .get::<_, Value<'_>>("criteria")
                .map_err(|_| invalid())?;
            let Some(criteria_array) = criteria_value.as_array() else {
                return Err(invalid());
            };
            if criteria_array.is_empty() {
                return Err(invalid());
            }
            let mut criteria = Vec::new();
            for index in 0..criteria_array.len() {
                let criterion: Value<'_> = criteria_array.get(index).map_err(|_| invalid())?;
                let Some(criterion) = string_value(&criterion).filter(|text| !text.is_empty())
                else {
                    return Err(invalid());
                };
                criteria.push(criterion);
            }
            Ok(DecisionQuestion::Score {
                name: id.to_string(),
                instructions,
                criteria,
            })
        }
        _ => Err(invalid()),
    }
}

/// The text of an object field when it is a non-empty string.
fn non_empty_string_field<'js>(object: &Object<'js>, field: &str) -> Option<String> {
    let value: Value<'js> = object.get(field).ok()?;
    string_value(&value).filter(|text| !text.is_empty())
}

/// The text of an object field when it is a string.
fn string_field(object: &Object<'_>, field: &str) -> Option<String> {
    let value: Value<'_> = object.get(field).ok()?;
    string_value(&value)
}

/// The text of a value when it is a string.
fn string_value(value: &Value<'_>) -> Option<String> {
    value.as_string()?.to_string().ok()
}

/// Convert the runner's per-item results into the index-aligned JavaScript
/// result array, exactly `expected_len` entries long.
///
/// A success carries its whole answer set keyed by question id and is marked
/// `ok: true`; a failure carries the runner's string unchanged under
/// `ok: false`. Missing indices become locally generated per-item failures so
/// one item never fails the batch, and results beyond the input length are
/// ignored.
fn convert_decide_results(
    results: &[Result<DecisionResponse, String>],
    expected_len: usize,
) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = (0..expected_len)
        .map(|index| match results.get(index) {
            Some(Ok(response)) => {
                let answers: serde_json::Map<String, serde_json::Value> = response
                    .answers
                    .iter()
                    .map(|(id, answer)| (id.clone(), convert_decision_answer(answer)))
                    .collect();
                serde_json::json!({ "ok": true, "answers": answers })
            }
            Some(Err(error)) => serde_json::json!({ "ok": false, "error": error }),
            None => serde_json::json!({
                "ok": false,
                "error": format!(
                    "tools.decide: decision runner returned no result for state at index {index}"
                ),
            }),
        })
        .collect();
    serde_json::Value::Array(entries)
}

/// Convert one decoded answer into the JavaScript-facing answer object, with
/// the runner's numeric values carried through unchanged.
fn convert_decision_answer(answer: &DecisionAnswer) -> serde_json::Value {
    match answer {
        DecisionAnswer::Bool { probability } => {
            serde_json::json!({ "type": "bool", "probability": probability })
        }
        DecisionAnswer::Choice {
            choice,
            confidence,
            probabilities,
        } => serde_json::json!({
            "type": "choice",
            "choice": choice,
            "confidence": confidence,
            "probabilities": probabilities,
        }),
        DecisionAnswer::Score { score, confidence } => serde_json::json!({
            "type": "score",
            "score": score,
            "confidence": confidence,
        }),
    }
}

/// Resolve a relative path under `root`, rejecting empty paths, absolute paths,
/// `..` traversal components, and symlinks (file or directory) that point
/// outside the canonical project root.
pub fn resolve_confined_path(root: &Path, raw_path: &str) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".to_string());
    }

    let candidate = Path::new(raw_path);
    if candidate.is_absolute() {
        return Err(format!(
            "path `{raw_path}` must be relative to the project root, not absolute"
        ));
    }

    let mut normal_components = Vec::new();
    for component in candidate.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normal_components.push(part),
            Component::ParentDir => {
                return Err(format!(
                    "path `{raw_path}` contains `..`, which is not allowed outside the project root"
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "path `{raw_path}` must be relative to the project root"
                ));
            }
        }
    }

    if normal_components.is_empty() {
        return Err(format!("path `{raw_path}` does not name a file"));
    }

    let canonical_root = fs::canonicalize(root).map_err(|e| {
        format!(
            "could not canonicalize project root `{}`: {e}",
            root.display()
        )
    })?;

    let mut current = canonical_root.clone();
    for part in normal_components {
        current.push(part);
        if fs::symlink_metadata(&current).is_ok() {
            let resolved = fs::canonicalize(&current).map_err(|_| {
                format!("path `{raw_path}` escapes or cannot be resolved inside the project root")
            })?;
            if !resolved.starts_with(&canonical_root) {
                return Err(format!(
                    "path `{raw_path}` escapes the project root `{}`",
                    canonical_root.display()
                ));
            }
            current = resolved;
        }
    }

    if !current.starts_with(&canonical_root) {
        return Err(format!(
            "path `{raw_path}` escapes the project root `{}`",
            canonical_root.display()
        ));
    }

    Ok(current)
}

/// Validate an optional git pathspec/glob argument so it cannot traverse
/// outside the project root.
fn validate_glob(glob: &str) -> Result<(), String> {
    if glob.starts_with('/') {
        return Err(format!(
            "glob `{glob}` must be relative to the project root"
        ));
    }
    let path = Path::new(glob);
    for component in path.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(format!(
                "glob `{glob}` may not reference parent or root directories"
            ));
        }
    }
    Ok(())
}

/// `tools.read(path)`: read a UTF-8 file relative to `root`.
pub fn host_read(root: &Path, path: &str) -> Result<String, String> {
    host_read_range(root, path, None, None)
}

/// `tools.read(path, startLine?, endLine?)`: read a UTF-8 file relative to `root`,
/// optionally slicing 1-based inclusive line numbers `[start_line..=end_line]`.
pub fn host_read_range(
    root: &Path,
    path: &str,
    start_line: Option<isize>,
    end_line: Option<isize>,
) -> Result<String, String> {
    let resolved = resolve_confined_path(root, path)?;
    let content =
        fs::read_to_string(&resolved).map_err(|e| format!("tools.read(`{path}`): {e}"))?;

    if start_line.is_none() && end_line.is_none() {
        return Ok(content);
    }

    let start = start_line.unwrap_or(1);
    if start < 1 {
        return Err(format!(
            "tools.read(`{path}`): `startLine` must be >= 1, got {start}"
        ));
    }
    let start_idx = (start as usize) - 1;

    if let Some(end) = end_line {
        if end < 1 {
            return Err(format!(
                "tools.read(`{path}`): `endLine` must be >= 1, got {end}"
            ));
        }
        if end < start {
            return Err(format!(
                "tools.read(`{path}`): `endLine` ({end}) must be >= `startLine` ({start})"
            ));
        }
        let count = (end as usize) - start_idx;
        Ok(content
            .lines()
            .skip(start_idx)
            .take(count)
            .collect::<Vec<_>>()
            .join("\n"))
    } else {
        Ok(content
            .lines()
            .skip(start_idx)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

/// `tools.write(path, content)`: overwrite or create a UTF-8 file relative to `root`.
pub fn host_write(root: &Path, path: &str, content: &str) -> Result<(), String> {
    let resolved = resolve_confined_path(root, path)?;
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!("tools.write(`{path}`): could not create parent directory: {e}")
        })?;
    }
    fs::write(&resolved, content).map_err(|e| format!("tools.write(`{path}`): {e}"))
}

/// The Unicode scalar a UTF-8 byte-order mark decodes to.
const UTF8_BOM: char = '\u{FEFF}';

/// The LF-normalized search view of a file plus the mapping from a view byte
/// boundary back to the corresponding source byte boundary.
struct LfView {
    text: String,
    source_offsets: Vec<usize>,
}

impl LfView {
    /// Build the search view for `source`, replacing each `\r\n` with `\n`
    /// and remembering where every view byte came from.
    fn new(source: &str) -> Self {
        let bytes = source.as_bytes();
        let mut text = String::with_capacity(source.len());
        let mut source_offsets = Vec::with_capacity(source.len() + 1);
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                source_offsets.push(index);
                text.push('\n');
                index += 2;
            } else {
                let ch = source[index..]
                    .chars()
                    .next()
                    .expect("index is always a char boundary");
                let width = ch.len_utf8();
                for offset in 0..width {
                    source_offsets.push(index + offset);
                }
                text.push(ch);
                index += width;
            }
        }
        source_offsets.push(bytes.len());
        Self {
            text,
            source_offsets,
        }
    }

    /// The source byte boundary corresponding to `view_offset`.
    fn source_offset(&self, view_offset: usize) -> usize {
        self.source_offsets[view_offset]
    }
}

/// `\r\n` -> `\n`, leaving every other byte alone.
fn normalize_line_feeds(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The dominant line ending of `source`: CRLF when it has more CRLF than bare
/// LF endings, otherwise LF (ties and files without endings are LF).
fn dominant_line_ending(source: &str) -> &'static str {
    let crlf = source.matches("\r\n").count();
    let lf = source.matches('\n').count() - crlf;
    if crlf > lf { "\r\n" } else { "\n" }
}

/// Format replacement text with `line_ending`: CRLF is normalized to LF first,
/// then every LF is written in the dominant style.
fn format_replacement(new_text: &str, line_ending: &str) -> String {
    let normalized = normalize_line_feeds(new_text);
    if line_ending == "\r\n" {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    }
}

/// Non-overlapping exact occurrences of `needle` in `haystack`.
fn exact_match_ranges(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    haystack
        .match_indices(needle)
        .map(|(start, matched)| (start, start + matched.len()))
        .collect()
}

/// One line of an LF-normalized view, with both possible end offsets.
struct ViewLine<'a> {
    start: usize,
    end_with_newline: usize,
    end_without_newline: usize,
    has_newline: bool,
    text: &'a str,
}

/// Split `view` into line spans that remember whether a newline is present.
fn view_lines(view: &str) -> Vec<ViewLine<'_>> {
    let mut lines = Vec::new();
    let mut offset = 0;
    for segment in view.split_inclusive('\n') {
        let has_newline = segment.ends_with('\n');
        let text = if has_newline {
            &segment[..segment.len() - 1]
        } else {
            segment
        };
        let start = offset;
        let end_with_newline = offset + segment.len();
        let end_without_newline = start + text.len();
        lines.push(ViewLine {
            start,
            end_with_newline,
            end_without_newline,
            has_newline,
            text,
        });
        offset = end_with_newline;
    }
    lines
}

/// Non-overlapping line-based occurrences of `search` in `view`, comparing each
/// corresponding line after removing only trailing ASCII spaces and tabs.
fn trimmed_line_match_ranges(view: &str, search: &str) -> Vec<(usize, usize)> {
    let trailing_newline = search.ends_with('\n');
    let mut expected: Vec<&str> = search.split('\n').collect();
    if trailing_newline {
        expected.pop();
    }
    if expected.is_empty() {
        return Vec::new();
    }
    let expected: Vec<&str> = expected
        .iter()
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();

    let lines = view_lines(view);
    if lines.len() < expected.len() {
        return Vec::new();
    }

    let mut ranges = Vec::new();
    for start_line in 0..=(lines.len() - expected.len()) {
        let window = &lines[start_line..start_line + expected.len()];
        let all_match = window
            .iter()
            .zip(&expected)
            .all(|(line, wanted)| line.text.trim_end_matches([' ', '\t']) == *wanted);
        if !all_match {
            continue;
        }
        let last = &window[window.len() - 1];
        if trailing_newline && !last.has_newline {
            continue;
        }
        let start = window[0].start;
        let end = if trailing_newline {
            last.end_with_newline
        } else {
            last.end_without_newline
        };
        if ranges
            .last()
            .is_some_and(|&(_, previous_end)| previous_end > start)
        {
            continue;
        }
        ranges.push((start, end));
    }
    ranges
}

/// The 1-based source line on which the occurrence starting at `offset` begins.
fn start_line_number(view: &str, offset: usize) -> usize {
    1 + view.as_bytes()[..offset]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
}

/// `tools.replace(path, old_text, new_text)`: replace exactly one occurrence of
/// `old_text` with `new_text` in `path`. Errors on zero or more than one match.
pub fn host_replace(root: &Path, path: &str, old_text: &str, new_text: &str) -> Result<(), String> {
    if old_text.is_empty() {
        return Err(format!(
            "tools.replace(`{path}`): `old_text` must not be empty"
        ));
    }
    if old_text == new_text {
        return Err(format!(
            "tools.replace(`{path}`): `old_text` and `new_text` must differ"
        ));
    }

    let resolved = resolve_confined_path(root, path)?;
    let content =
        fs::read_to_string(&resolved).map_err(|e| format!("tools.replace(`{path}`): {e}"))?;

    let (bom, body) = match content.strip_prefix(UTF8_BOM) {
        Some(body) => (&content[..UTF8_BOM.len_utf8()], body),
        None => ("", content.as_str()),
    };

    let view = LfView::new(body);
    let search = normalize_line_feeds(old_text);
    let mut ranges = exact_match_ranges(&view.text, &search);
    if ranges.is_empty() {
        ranges = trimmed_line_match_ranges(&view.text, &search);
    }

    if ranges.is_empty() {
        return Err(format!(
            "tools.replace(`{path}`): `old_text` matched 0 occurrences; expected exactly 1"
        ));
    }

    if ranges.len() > 1 {
        let matches = ranges.len();
        let starts: Vec<String> = ranges
            .iter()
            .map(|&(start, _)| start_line_number(&view.text, start).to_string())
            .collect();
        let listed = if matches <= 5 {
            format!("at lines {}", starts.join(", "))
        } else {
            format!("first 5 at lines {}", starts[..5].join(", "))
        };
        return Err(format!(
            "tools.replace(`{path}`): `old_text` matched {matches} occurrences; expected exactly 1 ({listed}; add surrounding context lines)"
        ));
    }

    let (start, end) = ranges[0];
    let source_start = view.source_offset(start);
    let source_end = view.source_offset(end);
    let replacement = format_replacement(new_text, dominant_line_ending(body));

    let mut updated = String::with_capacity(bom.len() + body.len() + replacement.len());
    updated.push_str(bom);
    updated.push_str(&body[..source_start]);
    updated.push_str(&replacement);
    updated.push_str(&body[source_end..]);

    fs::write(&resolved, updated).map_err(|e| format!("tools.replace(`{path}`): {e}"))
}

/// Strip every leading `./` component so an explicitly relative artifact glob
/// is recognized however many times the caller prefixes it.
fn strip_leading_dot_slashes(path: &str) -> &str {
    let mut stripped = path;
    while let Some(rest) = stripped.strip_prefix("./") {
        stripped = rest;
    }
    stripped
}

/// Whether `glob` names the `.ejaj/` run-artifact directory itself or a path
/// inside it, once repeated `./` prefixes are removed.
fn is_explicit_artifact_glob(glob: &str) -> bool {
    let stripped = strip_leading_dot_slashes(glob);
    stripped == RUN_ARTIFACT_DIR
        || stripped
            .strip_prefix(RUN_ARTIFACT_DIR)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `path` is the artifact directory's own `.gitignore`, which is
/// bookkeeping rather than a run artifact and is never revealed, however many
/// `./` prefixes the caller's glob or Git's output carries.
fn is_artifact_ignore_file(path: &str) -> bool {
    let stripped = strip_leading_dot_slashes(path);
    stripped
        .strip_prefix(RUN_ARTIFACT_DIR)
        .is_some_and(|rest| rest == "/.gitignore")
}

/// `tools.list(glob?)` with the phase capability applied: an explicit artifact
/// glob reveals the run artifacts only when `artifact_access` is granted;
/// every other call keeps the ordinary exclusion.
fn host_list_with_access(
    root: &Path,
    glob: Option<&str>,
    artifact_access: bool,
) -> Result<Vec<String>, String> {
    match glob.filter(|g| !g.is_empty()) {
        Some(pattern) if artifact_access && is_explicit_artifact_glob(pattern) => {
            host_list_artifacts(root, pattern)
        }
        _ => host_list(root, glob),
    }
}

/// `tools.list(glob?)`: list tracked and untracked-not-ignored files using
/// `git ls-files --cached --others --exclude-standard`.
///
/// The `.ejaj/` run artifacts are excluded -- whether they are tracked or
/// untracked, and whatever glob the caller passes -- so discovery never
/// reveals the run's own handoffs and spill logs. With no caller glob, the
/// whole project root is the positive pathspec the exclusion is subtracted
/// from; a caller glob replaces it and therefore keeps narrowing the listing.
pub fn host_list(root: &Path, glob: Option<&str>) -> Result<Vec<String>, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args(["ls-files", "--cached", "--others", "--exclude-standard"]);

    cmd.arg("--");
    match glob.filter(|g| !g.is_empty()) {
        Some(pattern) => {
            validate_glob(pattern)?;
            cmd.arg(pattern);
        }
        None => {
            cmd.arg(WHOLE_TREE_PATHSPEC);
        }
    }
    cmd.arg(RUN_ARTIFACT_PATHSPEC);

    let output = cmd
        .output()
        .map_err(|e| format!("tools.list: failed to run `git ls-files`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "tools.list: `git ls-files` exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .filter(|line| !line.is_empty())
        .filter(|line| !is_run_artifact(line))
        .map(str::to_string)
        .collect())
}

/// `tools.list(glob)` for an explicit artifact glob: list tracked, untracked
/// and ignored files under `.ejaj/` with `git ls-files --cached --others`
/// (deliberately *without* `--exclude-standard`) and no artifact exclusion.
/// The command only reads, so the repository is left exactly as it was.
fn host_list_artifacts(root: &Path, glob: &str) -> Result<Vec<String>, String> {
    validate_glob(glob)?;
    if !root.join(RUN_ARTIFACT_DIR).is_dir() {
        return Ok(Vec::new());
    }

    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args(["ls-files", "--cached", "--others"]);
    cmd.arg("--").arg(glob);

    let output = cmd
        .output()
        .map_err(|e| format!("tools.list: failed to run `git ls-files`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "tools.list: `git ls-files` exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .filter(|line| !line.is_empty())
        .filter(|line| !is_artifact_ignore_file(line))
        .map(str::to_string)
        .collect())
}

/// `tools.grep(pattern, glob?)` with the phase capability applied: an explicit
/// artifact glob searches the run artifacts only when `artifact_access` is
/// granted; every other call keeps the ordinary exclusion.
fn host_grep_with_access(
    root: &Path,
    pattern: &str,
    glob: Option<&str>,
    artifact_access: bool,
) -> Result<Vec<GrepMatch>, String> {
    match glob.filter(|g| !g.is_empty()) {
        Some(glob_pattern) if artifact_access && is_explicit_artifact_glob(glob_pattern) => {
            host_grep_artifacts(root, pattern, glob_pattern)
        }
        _ => host_grep(root, pattern, glob),
    }
}

/// `tools.grep(pattern, glob?)`: search tracked and untracked-not-ignored files
/// using `git grep`.
///
/// The `.ejaj/` run artifacts are excluded -- tracked or untracked, and
/// whatever glob the caller passes -- so search never returns the run's own
/// handoffs and spill logs. With no caller glob, the whole project root is the
/// positive pathspec the exclusion is subtracted from; an ordinary glob
/// replaces it and therefore keeps narrowing the search.
///
/// The output is NUL-delimited (`-z`): each record carries the path, the line
/// number and the matched text separated by NUL characters, so a colon in
/// either the path or the text is never mistaken for a field separator.
///
/// At most [`GREP_MATCH_LIMIT`] matches are materialized: parsing stops as soon
/// as that many valid, non-artifact records have been collected, so the first
/// matches in `git grep` order are the ones returned. Each match's source-line
/// content is independently capped at [`GREP_LINE_MAX_BYTES`] on a UTF-8
/// character boundary with an exact additive omission marker.
fn host_grep(root: &Path, pattern: &str, glob: Option<&str>) -> Result<Vec<GrepMatch>, String> {
    if pattern.is_empty() {
        return Err("tools.grep: `pattern` must not be empty".to_string());
    }

    let mut cmd = Command::new("git");
    cmd.current_dir(root).args([
        "grep",
        "-n",
        "-z",
        "--untracked",
        "-I",
        "--no-color",
        "-e",
        pattern,
    ]);

    cmd.arg("--");
    match glob.filter(|g| !g.is_empty()) {
        Some(glob_pattern) => {
            validate_glob(glob_pattern)?;
            cmd.arg(glob_pattern);
        }
        None => {
            cmd.arg(WHOLE_TREE_PATHSPEC);
        }
    }
    cmd.arg(RUN_ARTIFACT_PATHSPEC);

    let output = cmd
        .output()
        .map_err(|e| format!("tools.grep: failed to run `git grep`: {e}"))?;

    match output.status.code() {
        Some(0) => {}
        // `git grep` exits 1 when no lines matched.
        Some(1) => return Ok(Vec::new()),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "tools.grep: `git grep` exited with {}: {}",
                output.status,
                stderr.trim()
            ));
        }
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut results = Vec::new();
    for line in stdout.lines() {
        // Stop materializing records as soon as the cap is reached: the
        // remaining output is never parsed and no further `GrepMatch` is built.
        if results.len() >= GREP_MATCH_LIMIT {
            break;
        }
        if let Some((path, rest)) = line.split_once('\0')
            && let Some((line_no, text)) = rest.split_once('\0')
            && let Ok(parsed_line) = line_no.parse::<usize>()
            && !is_run_artifact(path)
        {
            results.push(GrepMatch {
                path: path.to_string(),
                line: parsed_line,
                text: cap_grep_line(text, GREP_LINE_MAX_BYTES),
            });
        }
    }
    Ok(results)
}

/// `tools.grep(pattern, glob)` for an explicit artifact glob: search tracked,
/// untracked and ignored files under `.ejaj/` with `git grep --no-index`, which
/// reads the working tree directly and therefore sees artifacts the index and
/// the ignore rules hide. The glob and the pattern are validated before Git
/// runs, an absent artifact directory is an empty result, and the ordinary
/// match-count and per-line caps still apply.
fn host_grep_artifacts(root: &Path, pattern: &str, glob: &str) -> Result<Vec<GrepMatch>, String> {
    if pattern.is_empty() {
        return Err("tools.grep: `pattern` must not be empty".to_string());
    }
    validate_glob(glob)?;
    if !root.join(RUN_ARTIFACT_DIR).is_dir() {
        return Ok(Vec::new());
    }

    let mut cmd = Command::new("git");
    cmd.current_dir(root).args([
        "grep",
        "--no-index",
        "-n",
        "-z",
        "-I",
        "--no-color",
        "-e",
        pattern,
    ]);
    cmd.arg("--").arg(glob);

    let output = cmd
        .output()
        .map_err(|e| format!("tools.grep: failed to run `git grep`: {e}"))?;

    match output.status.code() {
        Some(0) => {}
        // `git grep` exits 1 when no lines matched.
        Some(1) => return Ok(Vec::new()),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "tools.grep: `git grep` exited with {}: {}",
                output.status,
                stderr.trim()
            ));
        }
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut results = Vec::new();
    for line in stdout.lines() {
        // Stop materializing records as soon as the cap is reached: the
        // remaining output is never parsed and no further `GrepMatch` is built.
        if results.len() >= GREP_MATCH_LIMIT {
            break;
        }
        if let Some((path, rest)) = line.split_once('\0')
            && let Some((line_no, text)) = rest.split_once('\0')
            && let Ok(parsed_line) = line_no.parse::<usize>()
            && !is_artifact_ignore_file(path)
        {
            results.push(GrepMatch {
                path: path.to_string(),
                line: parsed_line,
                text: cap_grep_line(text, GREP_LINE_MAX_BYTES),
            });
        }
    }
    Ok(results)
}

/// Retain at most `limit` UTF-8 bytes of one matched line, stopping at a
/// character boundary, and append the exact additive omission marker when the
/// source line is longer. The marker is not part of the retained-content cap.
fn cap_grep_line(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let end = floor_char_boundary(text, limit);
    let omitted = text.len() - end;
    format!(
        "{}... [line truncated to {limit} bytes; +{omitted} bytes]",
        &text[..end]
    )
}

/// The largest untracked file rendered as a diff, in bytes. A bigger file is
/// named rather than carried: the model reads the change set, not a database.
const UNTRACKED_FILE_LIMIT_BYTES: usize = 256 * 1024;

/// One git command rooted at `root`, with optional locking disabled so a
/// read-only binding can never rewrite the index it only meant to read.
fn git_read(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root).env("GIT_OPTIONAL_LOCKS", "0");
    cmd
}

/// Run one git subcommand for the change set and return its stdout, or its
/// stderr as the error handed back to the model.
fn git_stdout(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_read(root)
        .args(args)
        .output()
        .map_err(|e| format!("tools.diff: failed to run `git {}`: {e}", args.join(" ")))?;

    if !output.status.success() {
        return Err(format!(
            "tools.diff: `git {}` exited with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Whether a repository-relative `path` is part of the `.ejaj/` run artifacts --
/// the snapshots, reports and handoff documents of the run itself -- which the
/// change set must never contain.
fn is_run_artifact(path: &str) -> bool {
    path == ".ejaj" || path.starts_with(".ejaj/")
}

/// The run-artifact directory, as it appears at the repository root.
const RUN_ARTIFACT_DIR: &str = ".ejaj";

/// The pathspec that keeps every `.ejaj/` run artifact out of discovery and
/// diff output.
const RUN_ARTIFACT_PATHSPEC: &str = ":(exclude).ejaj";

/// The positive pathspec paired with the artifact exclusion when a discovery
/// command has no caller glob: the whole project root, minus run artifacts.
const WHOLE_TREE_PATHSPEC: &str = ".";

/// `tools.diff()`: the repository-root change set as unified diff text.
///
/// The change set is the staged and unstaged modifications of tracked files
/// plus every non-ignored untracked file, and nothing else: ignored paths are
/// filtered by `git ls-files --others --exclude-standard`, and the `.ejaj/` run
/// artifacts are excluded from both halves. The binding only reads -- every git
/// command runs with `GIT_OPTIONAL_LOCKS=0`, so even the index is left exactly
/// as it was -- and nothing is staged, stashed or written.
pub fn host_diff(root: &Path) -> Result<String, String> {
    host_diff_scoped(root, None)
}

/// `tools.diff(path?)`: the change set of one file or directory prefix when a
/// path is given, and the whole repository change set when it is not.
pub fn host_diff_scoped(root: &Path, path: Option<&str>) -> Result<String, String> {
    let pathspec = match path {
        Some(raw_path) => Some(validate_scoped_diff_path(root, raw_path)?),
        None => None,
    };
    let mut text = tracked_diff(root, pathspec.as_deref())?;
    for path in untracked_paths(root, pathspec.as_deref())? {
        if is_run_artifact(&path) {
            continue;
        }
        text.push_str(&new_file_diff(root, &path));
    }
    Ok(text)
}

/// Repository-root directories a scoped diff may never name: the version
/// control store, the build output, and the run artifacts. Only an exact first
/// component is forbidden, so ordinary siblings that merely share a name
/// prefix still scope normally.
const FORBIDDEN_DIFF_ROOTS: [&str; 3] = [".git", "target", RUN_ARTIFACT_DIR];

/// Validate a `tools.diff(path)` argument through `resolve_confined_path` and
/// return it as a normalized repository-relative pathspec: `./` components are
/// dropped and the components are joined with `/`.
///
/// A path whose first normalized component is a forbidden root directory is
/// rejected here, before any git subprocess runs, and the diff prefix names the
/// rejected path. Artifact access never widens this: `tools.diff` always
/// excludes the run artifacts.
fn validate_scoped_diff_path(root: &Path, raw_path: &str) -> Result<String, String> {
    resolve_confined_path(root, raw_path).map_err(|e| format!("tools.diff: {e}"))?;

    let normalized: Vec<String> = Path::new(raw_path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if let Some(first) = normalized.first()
        && FORBIDDEN_DIFF_ROOTS.contains(&first.as_str())
    {
        return Err(format!(
            "tools.diff: path `{raw_path}` is inside the forbidden `{first}` directory"
        ));
    }
    Ok(normalized.join("/"))
}

/// Every tracked change -- staged and unstaged -- as one unified diff against
/// `HEAD`. A repository with no commit yet has no `HEAD` to compare with, so
/// the staged and the unstaged halves are asked for separately instead.
fn tracked_diff(root: &Path, pathspec: Option<&str>) -> Result<String, String> {
    let has_head = git_read(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .map_err(|e| format!("tools.diff: failed to run `git rev-parse`: {e}"))?
        .status
        .success();

    if has_head {
        return git_stdout(root, &diff_args(&["diff", "HEAD"], pathspec));
    }

    let mut text = git_stdout(root, &diff_args(&["diff", "--cached"], pathspec))?;
    text.push_str(&git_stdout(root, &diff_args(&["diff"], pathspec))?);
    Ok(text)
}

/// One `git diff` argument list: the command prefix, the caller's optional
/// pathspec, and the run-artifact exclusion that always applies.
fn diff_args<'a>(prefix: &[&'a str], pathspec: Option<&'a str>) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(prefix.len() + 5);
    args.extend_from_slice(prefix);
    args.extend_from_slice(&["--no-color", "--no-ext-diff", "--"]);
    if let Some(pathspec) = pathspec {
        args.push(pathspec);
    }
    args.push(RUN_ARTIFACT_PATHSPEC);
    args
}

/// Every untracked file that is not ignored, as `git ls-files --others
/// --exclude-standard` reports it. The list is read NUL-separated so a path
/// with a space or a non-ASCII character survives verbatim.
fn untracked_paths(root: &Path, pathspec: Option<&str>) -> Result<Vec<String>, String> {
    let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z"];
    if let Some(pathspec) = pathspec {
        args.push("--");
        args.push(pathspec);
    }
    let stdout = git_stdout(root, &args)?;
    Ok(stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// One untracked file rendered as a new-file unified diff, so the model reads
/// its content and not only its name. Binary and oversized files are named
/// rather than carried.
fn new_file_diff(root: &Path, path: &str) -> String {
    let header = format!("diff --git a/{path} b/{path}\n");
    let resolved = root.join(path);

    if let Ok(metadata) = fs::metadata(&resolved)
        && metadata.len() > UNTRACKED_FILE_LIMIT_BYTES as u64
    {
        return format!(
            "{header}--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n\
             +[new file omitted: {} bytes, larger than the {UNTRACKED_FILE_LIMIT_BYTES}-byte \
             diff limit]\n",
            metadata.len()
        );
    }

    let Ok(bytes) = fs::read(&resolved) else {
        return format!("{header}[unreadable new file: {path}]\n");
    };
    let Ok(content) = String::from_utf8(bytes) else {
        return format!("{header}Binary files /dev/null and b/{path} differ\n");
    };

    let mut section = format!("{header}--- /dev/null\n+++ b/{path}\n");
    if content.is_empty() {
        return section;
    }

    let ends_with_newline = content.ends_with('\n');
    let mut lines: Vec<&str> = content.split('\n').collect();
    if ends_with_newline {
        lines.pop();
    }
    section.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
    for line in lines {
        section.push('+');
        section.push_str(line);
        section.push('\n');
    }
    if !ends_with_newline {
        section.push_str("\\ No newline at end of file\n");
    }
    section
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::TokenUsage;
    use crate::llm::decisions::{
        DecisionAnswer, DecisionHandle, DecisionQuestion, DecisionResponse, DecisionRunner,
    };
    use serde_json::Value as JsonValue;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    /// Create a fresh temporary directory for one test.
    fn scratch_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ejaj-script-test-{}-{id}-{label}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir should be creatable");
        dir
    }

    /// Initialize a tiny git repository in `dir` so `tools.list` and
    /// `tools.grep` can run in complete isolation from the main repository.
    fn init_git_repo(dir: &Path) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(["init", "-q"])
            .status()
            .expect("git init should run");
        assert!(status.success(), "git init failed");
    }

    /// Run one git command in `dir`, failing the test if it does not exit 0.
    fn run_git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "ejaj tests")
            .env("GIT_AUTHOR_EMAIL", "ejaj@example.com")
            .env("GIT_COMMITTER_NAME", "ejaj tests")
            .env("GIT_COMMITTER_EMAIL", "ejaj@example.com")
            .output()
            .expect("git is installed and runs");
        assert!(
            output.status.success(),
            "`git {}` failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The repository state a read-only binding must not change: the porcelain
    /// status, which names both the staged and the unstaged half of every path.
    fn repo_state(dir: &Path) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .expect("git is installed and runs");
        assert!(output.status.success(), "`git status --porcelain` failed");
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    /// `tools.diff()` over an isolated repository: the staged and the unstaged
    /// tracked changes and the non-ignored untracked files are carried, the
    /// ignored paths and the `.ejaj/` run artifacts are not, and the repository
    /// -- working tree, index and status -- is left exactly as it was.
    #[test]
    fn diff_carries_the_change_set_and_leaves_the_repository_untouched() {
        let dir = scratch_dir("diff-change-set");
        init_git_repo(&dir);
        fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(dir.join("tracked.txt"), "one\n").unwrap();
        fs::write(dir.join("staged.txt"), "before\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        // An unstaged change to a tracked file.
        fs::write(dir.join("tracked.txt"), "one\ntwo\n").unwrap();
        // A staged change to a tracked file.
        fs::write(dir.join("staged.txt"), "staged content\n").unwrap();
        run_git(&dir, &["add", "staged.txt"]);
        // An untracked file that is not ignored.
        fs::write(dir.join("untracked.txt"), "untracked content\n").unwrap();
        // An untracked file that is ignored.
        fs::write(dir.join("ignored.txt"), "ignored content\n").unwrap();
        // Untracked run artifacts under `.ejaj/`.
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(dir.join(".ejaj/run/queue-report.md"), "run artifact\n").unwrap();

        let before = repo_state(&dir);
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let first = engine
            .run("return tools.diff();", &caps)
            .expect("tools.diff should succeed");
        let second = engine
            .run("return tools.diff();", &caps)
            .expect("tools.diff should succeed");

        assert!(
            first.contains("tracked.txt") && first.contains("+two"),
            "the unstaged tracked change is missing: {first}"
        );
        assert!(
            first.contains("staged.txt") && first.contains("+staged content"),
            "the staged tracked change is missing: {first}"
        );
        assert!(
            first.contains("untracked.txt") && first.contains("+untracked content"),
            "the untracked file is missing: {first}"
        );
        assert!(
            !first.contains("ignored.txt"),
            "an ignored path reached the change set: {first}"
        );
        assert!(
            !first.contains(".ejaj"),
            "a `.ejaj/` run artifact reached the change set: {first}"
        );

        assert_eq!(first, second, "the change set must be stable across calls");
        assert_eq!(
            repo_state(&dir),
            before,
            "tools.diff modified the repository"
        );
        assert_eq!(
            fs::read_to_string(dir.join("tracked.txt")).unwrap(),
            "one\ntwo\n",
            "tools.diff rewrote a working-tree file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The spill area the Bash handler writes under `.ejaj/` is a run artifact,
    /// not a change: it never reaches the change set, while an ordinary
    /// untracked file beside it still does.
    #[test]
    fn when_repository_diff_given_spill_files_and_visible_changes_then_excludes_only_ignored_spill_area()
     {
        let dir = scratch_dir("diff-spill");
        init_git_repo(&dir);
        fs::write(dir.join(".gitignore"), ".ejaj/\n").unwrap();
        fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(dir.join("tracked.txt"), "before\nvisible change\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/tool-output")).unwrap();
        fs::write(
            dir.join(".ejaj/tool-output/step-1-call-1.log"),
            "the complete raw bash output\n",
        )
        .unwrap();
        fs::write(dir.join("ordinary.txt"), "ordinary untracked\n").unwrap();

        let diff = host_diff(&dir).expect("tools.diff should succeed");

        assert!(
            diff.contains("tracked.txt") && diff.contains("+visible change"),
            "the ordinary tracked change is missing: {diff}"
        );
        assert!(
            diff.contains("ordinary.txt") && diff.contains("+ordinary untracked"),
            "the ordinary untracked file is missing: {diff}"
        );
        assert!(
            !diff.contains(".ejaj") && !diff.contains("step-1-call-1.log"),
            "the ignored spill area reached the change set: {diff}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A repository with no commit yet has no `HEAD` to compare with: the staged
    /// half and the unstaged half are asked for separately and both are carried.
    #[test]
    fn diff_works_before_the_first_commit() {
        let dir = scratch_dir("diff-no-head");
        init_git_repo(&dir);
        fs::write(dir.join("staged.txt"), "staged content\n").unwrap();
        run_git(&dir, &["add", "staged.txt"]);
        fs::write(dir.join("untracked.txt"), "untracked content\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);
        let text = engine
            .run("return tools.diff();", &caps)
            .expect("tools.diff should succeed");

        assert!(text.contains("+staged content"), "{text}");
        assert!(text.contains("+untracked content"), "{text}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Outside a git repository the binding reports a useful error instead of a
    /// panic or an empty change set.
    #[test]
    fn diff_reports_a_useful_error_outside_a_repository() {
        let dir = scratch_dir("diff-no-repo");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let error = engine
            .run("return tools.diff();", &caps)
            .expect_err("tools.diff must fail outside a git repository");
        assert!(
            error.starts_with("[ERROR: execute_script failed]"),
            "unexpected error shape: {error}"
        );
        assert!(error.contains("tools.diff"), "{error}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A single-file ask returns the staged and the unstaged half of that file
    /// only -- and, when the file is untracked, its new-file rendering -- with
    /// no other path's name or hunk alongside it.
    #[test]
    fn when_diff_given_single_file_path_then_returns_only_that_files_changes() {
        let dir = scratch_dir("diff-scoped-file");
        init_git_repo(&dir);
        fs::write(dir.join("alpha.txt"), "alpha\n").unwrap();
        fs::write(dir.join("beta.txt"), "beta\n").unwrap();
        fs::write(dir.join("other.txt"), "other\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        // A staged and then a further unstaged change to one file.
        fs::write(dir.join("alpha.txt"), "alpha\nstaged line\n").unwrap();
        run_git(&dir, &["add", "alpha.txt"]);
        fs::write(dir.join("alpha.txt"), "alpha\nstaged line\nunstaged line\n").unwrap();
        // A staged change to another tracked file.
        fs::write(dir.join("beta.txt"), "beta\nbeta staged\n").unwrap();
        run_git(&dir, &["add", "beta.txt"]);
        // A change to a third tracked file.
        fs::write(dir.join("other.txt"), "other\nother changed\n").unwrap();
        // An untracked file.
        fs::write(dir.join("fresh.txt"), "fresh content\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let alpha = engine
            .run("return tools.diff('alpha.txt');", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(alpha.contains("alpha.txt"), "{alpha}");
        assert!(alpha.contains("+staged line"), "{alpha}");
        assert!(alpha.contains("+unstaged line"), "{alpha}");
        assert!(!alpha.contains("beta.txt"), "{alpha}");
        assert!(!alpha.contains("other.txt"), "{alpha}");
        assert!(!alpha.contains("fresh.txt"), "{alpha}");

        let beta = engine
            .run("return tools.diff(\"beta.txt\");", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(beta.contains("+beta staged"), "{beta}");
        assert!(!beta.contains("alpha.txt"), "{beta}");

        let fresh = engine
            .run("return tools.diff('fresh.txt');", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(
            fresh.contains("new file mode") || fresh.contains("--- /dev/null"),
            "{fresh}"
        );
        assert!(fresh.contains("+++ b/fresh.txt"), "{fresh}");
        assert!(fresh.contains("+fresh content"), "{fresh}");
        assert!(!fresh.contains("alpha.txt"), "{fresh}");
        assert!(!fresh.contains("beta.txt"), "{fresh}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// The zero-argument form and an explicitly undefined argument are the same
    /// call: both stay byte-identical to the unscoped host function.
    #[test]
    fn when_diff_given_no_or_undefined_argument_then_matches_unscoped_output() {
        let dir = scratch_dir("diff-unscoped-regression");
        init_git_repo(&dir);
        fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(dir.join("tracked.txt"), "before\nafter\n").unwrap();
        fs::write(dir.join("untracked.txt"), "new content\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);
        let no_argument = engine
            .run("return tools.diff();", &caps)
            .expect("tools.diff should succeed");
        let undefined_argument = engine
            .run("return tools.diff(undefined);", &caps)
            .expect("tools.diff should succeed");
        let unscoped = host_diff(&dir).expect("host_diff should succeed");

        assert_eq!(no_argument, undefined_argument);
        assert_eq!(no_argument, unscoped);
        assert!(no_argument.contains("+after"), "{no_argument}");
        assert!(no_argument.contains("+new content"), "{no_argument}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A directory prefix scopes the change set to everything under it, a
    /// `./`-prefixed file path names just that file, and a clean or
    /// non-matching path yields an empty change set rather than an error.
    #[test]
    fn when_diff_given_directory_or_dot_slash_prefix_then_returns_only_scoped_changes() {
        let dir = scratch_dir("diff-scoped-prefix");
        init_git_repo(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("src/a.txt"), "a\n").unwrap();
        fs::write(dir.join("src/b.txt"), "b\n").unwrap();
        fs::write(dir.join("docs/c.txt"), "c\n").unwrap();
        fs::write(dir.join("clean.txt"), "clean\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(dir.join("src/a.txt"), "a\na changed\n").unwrap();
        fs::write(dir.join("src/b.txt"), "b\nb changed\n").unwrap();
        fs::write(dir.join("docs/c.txt"), "c\nc changed\n").unwrap();
        fs::write(dir.join("src/untracked.txt"), "src untracked\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let by_directory = engine
            .run("return tools.diff('src');", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(by_directory.contains("src/a.txt"), "{by_directory}");
        assert!(by_directory.contains("+a changed"), "{by_directory}");
        assert!(by_directory.contains("src/b.txt"), "{by_directory}");
        assert!(by_directory.contains("+b changed"), "{by_directory}");
        assert!(by_directory.contains("src/untracked.txt"), "{by_directory}");
        assert!(by_directory.contains("+src untracked"), "{by_directory}");
        assert!(!by_directory.contains("docs/c.txt"), "{by_directory}");
        assert!(!by_directory.contains("clean.txt"), "{by_directory}");

        let by_dot_slash_file = engine
            .run("return tools.diff('./src/a.txt');", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(
            by_dot_slash_file.contains("src/a.txt"),
            "{by_dot_slash_file}"
        );
        assert!(
            by_dot_slash_file.contains("+a changed"),
            "{by_dot_slash_file}"
        );
        assert!(
            !by_dot_slash_file.contains("src/b.txt"),
            "{by_dot_slash_file}"
        );
        assert!(
            !by_dot_slash_file.contains("docs/c.txt"),
            "{by_dot_slash_file}"
        );

        let clean = engine
            .run("return tools.diff('clean.txt');", &caps)
            .expect("a clean path is not an error");
        assert_eq!(clean, "");

        let non_matching = engine
            .run("return tools.diff('does-not-exist.txt');", &caps)
            .expect("a non-matching path is not an error");
        assert_eq!(non_matching, "");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Scoped reads are stable and read-only: repeating one returns the same
    /// bytes and leaves the working tree, the index and the status untouched.
    #[test]
    fn when_diff_given_repeated_scoped_calls_then_returns_identical_output_and_leaves_repository_untouched()
     {
        let dir = scratch_dir("diff-scoped-read-only");
        init_git_repo(&dir);
        fs::write(dir.join("changed.txt"), "before\n").unwrap();
        fs::write(dir.join("staged.txt"), "before\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(dir.join("changed.txt"), "before\nafter\n").unwrap();
        fs::write(dir.join("staged.txt"), "staged change\n").unwrap();
        run_git(&dir, &["add", "staged.txt"]);

        let before_state = repo_state(&dir);
        let before_index = fs::read(dir.join(".git/index")).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);
        let first = engine
            .run("return tools.diff('changed.txt');", &caps)
            .expect("scoped tools.diff should succeed");
        let second = engine
            .run("return tools.diff('changed.txt');", &caps)
            .expect("scoped tools.diff should succeed");

        assert_eq!(first, second);
        assert!(first.contains("+after"), "{first}");
        assert!(!first.contains("staged.txt"), "{first}");
        assert_eq!(
            repo_state(&dir),
            before_state,
            "the scoped diff modified the repository status"
        );
        assert_eq!(
            fs::read(dir.join(".git/index")).unwrap(),
            before_index,
            "the scoped diff rewrote the index"
        );
        assert_eq!(
            fs::read_to_string(dir.join("changed.txt")).unwrap(),
            "before\nafter\n",
            "the scoped diff rewrote a working-tree file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Before the first commit there is no `HEAD`: the staged half, the
    /// unstaged half and the untracked rendering are each carried for a scoped
    /// path, and the unscoped form carries the same content.
    #[test]
    fn when_diff_given_no_commit_yet_then_scoped_covers_staged_unstaged_and_untracked() {
        let dir = scratch_dir("diff-scoped-no-head");
        init_git_repo(&dir);
        fs::write(dir.join("staged.txt"), "staged content\n").unwrap();
        run_git(&dir, &["add", "staged.txt"]);
        fs::write(dir.join("both.txt"), "base\n").unwrap();
        run_git(&dir, &["add", "both.txt"]);
        fs::write(dir.join("both.txt"), "base\nunstaged line\n").unwrap();
        fs::write(dir.join("untracked.txt"), "untracked content\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let staged = engine
            .run("return tools.diff('staged.txt');", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(staged.contains("staged.txt"), "{staged}");
        assert!(staged.contains("+staged content"), "{staged}");
        assert!(!staged.contains("untracked.txt"), "{staged}");

        let both = engine
            .run("return tools.diff('both.txt');", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(both.contains("+base"), "{both}");
        assert!(both.contains("+unstaged line"), "{both}");
        assert!(!both.contains("staged.txt"), "{both}");
        assert!(!both.contains("untracked.txt"), "{both}");

        let untracked = engine
            .run("return tools.diff('untracked.txt');", &caps)
            .expect("scoped tools.diff should succeed");
        assert!(untracked.contains("+++ b/untracked.txt"), "{untracked}");
        assert!(untracked.contains("+untracked content"), "{untracked}");
        assert!(!untracked.contains("staged.txt"), "{untracked}");

        let all = engine
            .run("return tools.diff();", &caps)
            .expect("tools.diff should succeed");
        assert!(all.contains("+staged content"), "{all}");
        assert!(all.contains("+base"), "{all}");
        assert!(all.contains("+unstaged line"), "{all}");
        assert!(all.contains("+untracked content"), "{all}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A scoped call outside a repository fails with the standard script-error
    /// wrapper, a `tools.diff:` prefix and the failed git operation named --
    /// never a panic and never an empty change set.
    #[test]
    fn when_diff_given_outside_repository_then_scoped_reports_useful_error() {
        let dir = scratch_dir("diff-scoped-no-repo");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let error = engine
            .run("return tools.diff('any.txt');", &caps)
            .expect_err("scoped tools.diff must fail outside a git repository");
        assert!(
            error.starts_with("[ERROR: execute_script failed]"),
            "unexpected error shape: {error}"
        );
        assert!(error.contains("tools.diff:"), "{error}");
        assert!(error.contains("git diff"), "{error}");
        assert!(!error.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Assert a rejected `tools.diff(path)` call carries the standard
    /// script-error wrapper, a body that begins with the diff prefix, each
    /// expected fragment, and never any rendered diff text.
    fn assert_diff_rejected(error: &str, expected_fragments: &[&str]) {
        let body = error
            .strip_prefix("[ERROR: execute_script failed]\n")
            .unwrap_or_else(|| panic!("unexpected error wrapper: {error}"));
        // The QuickJS exception renders as `Error: <message>`; the tool
        // message itself must begin with the diff prefix.
        let body = body.strip_prefix("Error: ").unwrap_or(body);
        assert!(
            body.starts_with("tools.diff:"),
            "the rejection must begin with the diff prefix: {error}"
        );
        for fragment in expected_fragments {
            assert!(
                body.contains(fragment),
                "the rejection must name `{fragment}`: {error}"
            );
        }
        assert!(
            !error.contains("diff --git") && !error.contains("@@"),
            "a rejected call returned diff text: {error}"
        );
    }

    /// Edge-case table: an empty, whitespace-only, absolute, parent-traversing
    /// or symlink-escaping path is rejected by the diff prefix naming the
    /// rejected path, and no diff text is returned.
    #[test]
    fn when_diff_given_invalid_scoped_path_then_rejects_with_diff_prefixed_error() {
        let dir = scratch_dir("diff-invalid-path");
        init_git_repo(&dir);
        fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);
        fs::write(dir.join("tracked.txt"), "before\nafter\n").unwrap();

        let outside = scratch_dir("diff-invalid-path-outside");
        fs::write(outside.join("secret.txt"), "secret\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("escape_link")).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let mut cases: Vec<(&str, Vec<&str>)> = vec![
            ("", vec!["path must not be empty"]),
            ("   ", vec!["path must not be empty"]),
            (
                "/etc/hosts",
                vec!["/etc/hosts", "relative to the project root"],
            ),
            (
                "../secret.txt",
                vec![
                    "../secret.txt",
                    "..",
                    "not allowed outside the project root",
                ],
            ),
            (
                "nested/../../secret.txt",
                vec!["nested/../../secret.txt", ".."],
            ),
        ];
        #[cfg(unix)]
        cases.push((
            "escape_link",
            vec!["escape_link", "escapes the project root"],
        ));

        for (bad_path, fragments) in cases {
            let code = format!("return tools.diff({bad_path:?});");
            let error = match engine.run(&code, &caps) {
                Err(error) => error,
                Ok(text) => panic!("tools.diff({bad_path:?}) must be rejected, got: {text}"),
            };
            assert_diff_rejected(&error, &fragments);
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    /// Edge-case table: a path whose first component, after discarding `./`
    /// components, is the version-control directory, the build-output
    /// directory or the run-artifact directory is rejected with the same
    /// diff-prefixed error shape.
    #[test]
    fn when_diff_given_forbidden_first_component_then_rejects_with_diff_prefixed_error() {
        let dir = scratch_dir("diff-forbidden-component");
        init_git_repo(&dir);
        fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(dir.join(".ejaj/run/report.md"), "run artifact\n").unwrap();
        run_git(&dir, &["add", "tracked.txt"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);
        fs::write(dir.join("tracked.txt"), "before\nafter\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        for bad_path in [".git", "target", ".ejaj", "./target"] {
            let code = format!("return tools.diff({bad_path:?});");
            let error = match engine.run(&code, &caps) {
                Err(error) => error,
                Ok(text) => panic!("tools.diff({bad_path:?}) must be rejected, got: {text}"),
            };
            assert_diff_rejected(&error, &[bad_path]);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Unauthorized/forbidden boundary: a run-artifact path is rejected even
    /// when the calling capabilities carry artifact access.
    #[test]
    fn when_diff_given_artifact_access_then_still_rejects_run_artifact_path() {
        let dir = scratch_dir("diff-forbidden-artifact-access");
        init_git_repo(&dir);
        fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(dir.join(".ejaj/run/report.md"), "run artifact\n").unwrap();
        run_git(&dir, &["add", "tracked.txt"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);
        fs::write(dir.join("tracked.txt"), "before\nafter\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir).with_artifact_access(true);

        for bad_path in [".ejaj", ".ejaj/run/report.md", "./.ejaj/run/report.md"] {
            let code = format!("return tools.diff({bad_path:?});");
            let error = match engine.run(&code, &caps) {
                Err(error) => error,
                Ok(text) => panic!("tools.diff({bad_path:?}) must be rejected, got: {text}"),
            };
            assert_diff_rejected(&error, &[bad_path, "forbidden"]);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Minimum valid boundary: a sibling file whose name only shares a prefix
    /// with a forbidden directory is not rejected and scopes normally.
    #[test]
    fn when_diff_given_name_prefix_sibling_then_allows_valid_path() {
        let dir = scratch_dir("diff-name-prefix-sibling");
        init_git_repo(&dir);
        fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(dir.join("target-notes.txt"), "notes\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(dir.join(".gitignore"), "ignored.txt\nother-ignored.txt\n").unwrap();
        fs::write(dir.join("target-notes.txt"), "notes\nmore notes\n").unwrap();
        fs::write(dir.join(".ejaj-notes.md"), "artifact-adjacent note\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let gitignore = engine
            .run("return tools.diff('.gitignore');", &caps)
            .expect("a sibling of the version-control directory must scope");
        assert!(gitignore.contains(".gitignore"), "{gitignore}");
        assert!(gitignore.contains("+other-ignored.txt"), "{gitignore}");
        assert!(!gitignore.contains("target-notes.txt"), "{gitignore}");
        assert!(!gitignore.contains(".ejaj-notes.md"), "{gitignore}");

        let target_sibling = engine
            .run("return tools.diff('target-notes.txt');", &caps)
            .expect("a sibling of the build-output directory must scope");
        assert!(
            target_sibling.contains("target-notes.txt"),
            "{target_sibling}"
        );
        assert!(target_sibling.contains("+more notes"), "{target_sibling}");
        assert!(!target_sibling.contains(".gitignore"), "{target_sibling}");

        let artifact_sibling = engine
            .run("return tools.diff('.ejaj-notes.md');", &caps)
            .expect("a sibling of the run-artifact directory must scope");
        assert!(
            artifact_sibling.contains("+++ b/.ejaj-notes.md"),
            "{artifact_sibling}"
        );
        assert!(
            artifact_sibling.contains("+artifact-adjacent note"),
            "{artifact_sibling}"
        );
        assert!(
            !artifact_sibling.contains("target-notes.txt"),
            "{artifact_sibling}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Contract invariant: run-artifact changes never appear in either the
    /// scoped or the unscoped change set, whether or not artifact access is
    /// granted, while an ordinary tracked change still does.
    #[test]
    fn when_diff_given_run_artifact_changes_then_excludes_them_from_scoped_and_unscoped_output() {
        let dir = scratch_dir("diff-run-artifact-exclusion");
        init_git_repo(&dir);
        fs::write(dir.join("kept.txt"), "before\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(
            dir.join(".ejaj/run/tracked.md"),
            "tracked artifact before\n",
        )
        .unwrap();
        run_git(&dir, &["add", "kept.txt"]);
        run_git(&dir, &["add", "-f", ".ejaj/run/tracked.md"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(dir.join("kept.txt"), "before\nkept change\n").unwrap();
        fs::write(dir.join(".ejaj/run/tracked.md"), "tracked artifact after\n").unwrap();
        fs::write(dir.join(".ejaj/run/untracked.md"), "untracked artifact\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/session/tools-output")).unwrap();
        fs::write(
            dir.join(".ejaj/session/tools-output/step-1-call-1.log"),
            "spill artifact\n",
        )
        .unwrap();

        let engine = QuickJsEngine::new();
        for artifact_access in [false, true] {
            let caps = Capabilities::read_only(&dir).with_artifact_access(artifact_access);
            let unscoped = engine
                .run("return tools.diff();", &caps)
                .expect("unscoped tools.diff should succeed");
            let scoped = engine
                .run("return tools.diff('kept.txt');", &caps)
                .expect("scoped tools.diff should succeed");

            for (label, text) in [("unscoped", unscoped.as_str()), ("scoped", scoped.as_str())] {
                assert!(
                    text.contains("+kept change"),
                    "the ordinary change is missing from the {label} diff: {text}"
                );
                assert!(
                    !text.contains(".ejaj"),
                    "a run artifact reached the {label} diff: {text}"
                );
                assert!(
                    !text.contains("tracked artifact after"),
                    "a tracked run artifact reached the {label} diff: {text}"
                );
                assert!(
                    !text.contains("untracked artifact"),
                    "an untracked run artifact reached the {label} diff: {text}"
                );
                assert!(
                    !text.contains("spill artifact"),
                    "a spilled run artifact reached the {label} diff: {text}"
                );
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn defined_return_value_is_json_stringified() {
        let dir = scratch_dir("return-json");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run("({ answer: 40 + 2, ok: true })", &caps)
            .expect("script should succeed");
        assert_eq!(out, r#"{"answer":42,"ok":true}"#);

        let out_return = engine
            .run("const a = [1, 2, 3]; return a.map(x => x * 2);", &caps)
            .expect("top-level return should succeed");
        assert_eq!(out_return, "[2,4,6]");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undefined_return_falls_back_to_console_log_buffer() {
        let dir = scratch_dir("console-log");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(
                r#"console.log("first", 1); console.log({ second: true });"#,
                &caps,
            )
            .expect("script should succeed");
        assert_eq!(out, "first 1\n{\"second\":true}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn defined_return_takes_precedence_over_console_log() {
        let dir = scratch_dir("return-precedence");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(r#"console.log("noise"); return "distilled";"#, &caps)
            .expect("script should succeed");
        assert_eq!(out, "distilled");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ephemeral_scope_leaves_no_globals_between_calls() {
        let dir = scratch_dir("ephemeral");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        engine
            .run("globalThis.leaked = 99; return globalThis.leaked;", &caps)
            .expect("first script should succeed");
        let second = engine
            .run("return typeof globalThis.leaked;", &caps)
            .expect("second script should succeed");
        assert_eq!(second, "undefined");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_write_and_replace_round_trip_in_code_phase() {
        let dir = scratch_dir("rw-replace");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        let result = engine
            .run(
                r#"
                tools.write("sub/hello.txt", "hello world\ngoodbye world\n");
                tools.replace("sub/hello.txt", "hello world", "hi world");
                return tools.read("sub/hello.txt");
                "#,
                &caps,
            )
            .expect("script should succeed");
        assert_eq!(result, "hi world\ngoodbye world\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_supports_optional_one_based_inclusive_line_ranges() {
        let dir = scratch_dir("read-range");
        fs::write(dir.join("lines.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let middle = engine
            .run(r#"return tools.read("lines.txt", 2, 4);"#, &caps)
            .expect("range read should succeed");
        assert_eq!(middle, "two\nthree\nfour");

        let from_three = engine
            .run(r#"return tools.read("lines.txt", 3);"#, &caps)
            .expect("open-ended range read should succeed");
        assert_eq!(from_three, "three\nfour\nfive");

        let up_to_two = engine
            .run(r#"return tools.read("lines.txt", null, 2);"#, &caps)
            .expect("head range read should succeed");
        assert_eq!(up_to_two, "one\ntwo");

        let bad_start = engine
            .run(r#"return tools.read("lines.txt", 0, 2);"#, &caps)
            .expect_err("startLine < 1 must fail");
        assert!(bad_start.contains("`startLine` must be >= 1"));

        let inverted = engine
            .run(r#"return tools.read("lines.txt", 4, 2);"#, &caps)
            .expect_err("endLine < startLine must fail");
        assert!(inverted.contains("`endLine` (2) must be >= `startLine` (4)"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_multiple_occurrences_then_reports_one_based_line_numbers() {
        let dir = scratch_dir("replace-line-numbers");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        // Two occurrences on separate lines.
        fs::write(dir.join("pair.txt"), "one\ntwo one\n").unwrap();
        let pair = engine
            .run(r#"tools.replace("pair.txt", "one", "replacement");"#, &caps)
            .expect_err("two occurrences must fail");
        assert!(
            pair.contains(
                "tools.replace(`pair.txt`): `old_text` matched 2 occurrences; expected exactly 1 (at lines 1, 2; add surrounding context lines)"
            ),
            "unexpected two-occurrence diagnostics: {pair}"
        );

        // Three occurrences: two start on line 1 and the third on line 3.
        fs::write(dir.join("triple.txt"), "token token\nmiddle\ntoken\n").unwrap();
        let triple = engine
            .run(
                r#"tools.replace("triple.txt", "token", "replacement");"#,
                &caps,
            )
            .expect_err("three occurrences must fail");
        assert!(
            triple.contains(
                "tools.replace(`triple.txt`): `old_text` matched 3 occurrences; expected exactly 1 (at lines 1, 1, 3; add surrounding context lines)"
            ),
            "unexpected three-occurrence diagnostics: {triple}"
        );

        // Four occurrences on lines 1, 4, 7 and 10.
        fs::write(
            dir.join("quad.txt"),
            "alpha\nbeta\ngamma\nalpha\nbeta\ngamma\nalpha\nbeta\ngamma\nalpha\n",
        )
        .unwrap();
        let quad = engine
            .run(
                r#"tools.replace("quad.txt", "alpha", "replacement");"#,
                &caps,
            )
            .expect_err("four occurrences must fail");
        assert!(
            quad.contains(
                "tools.replace(`quad.txt`): `old_text` matched 4 occurrences; expected exactly 1 (at lines 1, 4, 7, 10; add surrounding context lines)"
            ),
            "unexpected four-occurrence diagnostics: {quad}"
        );

        // Five occurrences on one line each contribute that line.
        fs::write(dir.join("quint.txt"), "x x x x x\n").unwrap();
        let quint = engine
            .run(r#"tools.replace("quint.txt", "x", "replacement");"#, &caps)
            .expect_err("five occurrences must fail");
        assert!(
            quint.contains(
                "tools.replace(`quint.txt`): `old_text` matched 5 occurrences; expected exactly 1 (at lines 1, 1, 1, 1, 1; add surrounding context lines)"
            ),
            "unexpected five-occurrence diagnostics: {quint}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_more_than_five_occurrences_then_reports_only_first_five_lines() {
        let dir = scratch_dir("replace-first-five");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        fs::write(dir.join("many.txt"), "title\nx\nx\nx\nx\nx\nx\nx\n").unwrap();
        let many = engine
            .run(r#"tools.replace("many.txt", "x", "replacement");"#, &caps)
            .expect_err("seven occurrences must fail");
        assert!(
            many.contains(
                "tools.replace(`many.txt`): `old_text` matched 7 occurrences; expected exactly 1 (first 5 at lines 2, 3, 4, 5, 6; add surrounding context lines)"
            ),
            "unexpected capped diagnostics: {many}"
        );
        assert!(
            !many.contains(", 7"),
            "line numbers after the first five must be omitted: {many}"
        );

        // More than five starts on one line also cap at the first five entries.
        fs::write(dir.join("dense.txt"), "y y y y y y\n").unwrap();
        let dense = engine
            .run(r#"tools.replace("dense.txt", "y", "replacement");"#, &caps)
            .expect_err("six occurrences must fail");
        assert!(
            dense.contains(
                "tools.replace(`dense.txt`): `old_text` matched 6 occurrences; expected exactly 1 (first 5 at lines 1, 1, 1, 1, 1; add surrounding context lines)"
            ),
            "unexpected dense capped diagnostics: {dense}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_duplicate_occurrences_then_leaves_file_bytes_unchanged() {
        let dir = scratch_dir("replace-duplicate-bytes");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        // The two "aa" matches inside "aaa aaa" are selected non-overlapping
        // and both start on line 1.
        let uncapped_original = b"aaa aaa\nzzz\r\n".to_vec();
        fs::write(dir.join("uncapped.txt"), &uncapped_original).unwrap();
        let uncapped = engine
            .run(
                r#"tools.replace("uncapped.txt", "aa", "replacement");"#,
                &caps,
            )
            .expect_err("two non-overlapping occurrences must fail");
        assert!(
            uncapped.contains(
                "tools.replace(`uncapped.txt`): `old_text` matched 2 occurrences; expected exactly 1 (at lines 1, 1; add surrounding context lines)"
            ),
            "unexpected uncapped diagnostics: {uncapped}"
        );
        assert_eq!(
            fs::read(dir.join("uncapped.txt")).unwrap(),
            uncapped_original,
            "an uncapped duplicate failure rewrote the file"
        );

        let capped_original = b"hit\nhit\nhit\nhit\nhit\nhit\r\nhit\n".to_vec();
        fs::write(dir.join("capped.txt"), &capped_original).unwrap();
        let capped = engine
            .run(
                r#"tools.replace("capped.txt", "hit", "replacement");"#,
                &caps,
            )
            .expect_err("seven occurrences must fail");
        assert!(
            capped.contains(
                "tools.replace(`capped.txt`): `old_text` matched 7 occurrences; expected exactly 1 (first 5 at lines 1, 2, 3, 4, 5; add surrounding context lines)"
            ),
            "unexpected capped diagnostics: {capped}"
        );
        assert_eq!(
            fs::read(dir.join("capped.txt")).unwrap(),
            capped_original,
            "a capped duplicate failure rewrote the file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_duplicate_occurrences_then_preserves_existing_count_and_access_contracts()
     {
        let dir = scratch_dir("replace-contracts");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        fs::write(dir.join("exact.txt"), "alpha beta alpha\n").unwrap();
        let zero = engine
            .run(r#"tools.replace("exact.txt", "missing", "new");"#, &caps)
            .expect_err("zero occurrences must fail");
        assert!(
            zero.contains(
                "tools.replace(`exact.txt`): `old_text` matched 0 occurrences; expected exactly 1"
            ),
            "unexpected zero-match error: {zero}"
        );

        let many = engine
            .run(r#"tools.replace("exact.txt", "alpha", "gamma");"#, &caps)
            .expect_err("multiple exact occurrences must fail");
        assert!(
            many.contains(
                "tools.replace(`exact.txt`): `old_text` matched 2 occurrences; expected exactly 1 (at lines 1, 1; add surrounding context lines)"
            ),
            "unexpected exact multi-match error: {many}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("exact.txt")).unwrap(),
            "alpha beta alpha\n"
        );

        // The whitespace fallback enforces uniqueness too, using the selected
        // tier's starts for the line diagnostics.
        fs::write(dir.join("fallback.txt"), "alpha  \nheader\nalpha\t\n").unwrap();
        let fallback_many = engine
            .run(
                r#"tools.replace("fallback.txt", "alpha\n", "gamma\n");"#,
                &caps,
            )
            .expect_err("multiple fallback occurrences must fail");
        assert!(
            fallback_many.contains(
                "tools.replace(`fallback.txt`): `old_text` matched 2 occurrences; expected exactly 1 (at lines 1, 3; add surrounding context lines)"
            ),
            "unexpected fallback multi-match error: {fallback_many}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("fallback.txt")).unwrap(),
            "alpha  \nheader\nalpha\t\n"
        );

        // Read-only capabilities never expose replace.
        let read_only = Capabilities::read_only(&dir);
        let denied = engine
            .run(
                r#"tools.replace("exact.txt", "alpha", "gamma");"#,
                &read_only,
            )
            .expect_err("read-only capabilities must not expose replace");
        assert!(
            denied.starts_with("[ERROR: execute_script failed]"),
            "unexpected read-only error prefix: {denied}"
        );

        // Path confinement still rejects escapes before any write.
        let escaped = engine
            .run(
                r#"tools.replace("../outside.txt", "alpha", "gamma");"#,
                &caps,
            )
            .expect_err("a path outside the confined root must be rejected");
        assert!(
            escaped.contains("contains `..`"),
            "unexpected confinement error: {escaped}"
        );
        assert_eq!(
            fs::read_to_string(dir.join("exact.txt")).unwrap(),
            "alpha beta alpha\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_crlf_file_and_lf_old_text_then_matches_and_preserves_crlf_endings()
    {
        let dir = scratch_dir("replace-crlf");
        fs::write(
            dir.join("crlf.txt"),
            "first line\r\nsecond line\r\nthird line\r\n",
        )
        .unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        engine
            .run(
                r#"tools.replace("crlf.txt", "second line\nthird line", "SECOND\nTHIRD");"#,
                &caps,
            )
            .expect("LF search text must match the CRLF file");

        let persisted = fs::read(dir.join("crlf.txt")).unwrap();
        assert_eq!(
            String::from_utf8(persisted).expect("replacement output is UTF-8"),
            "first line\r\nSECOND\r\nTHIRD\r\n",
            "the replaced region and the untouched region must both keep CRLF endings"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_identical_old_and_new_text_then_returns_identical_error() {
        let dir = scratch_dir("replace-identical");
        fs::write(dir.join("same.txt"), "alpha\n").unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        let err = engine
            .run(r#"tools.replace("same.txt", "alpha", "alpha");"#, &caps)
            .expect_err("identical old and new text must fail");
        assert!(
            err.starts_with("[ERROR: execute_script failed]"),
            "unexpected prefix: {err}"
        );
        assert!(
            err.contains("tools.replace(`same.txt`): `old_text` and `new_text` must differ"),
            "unexpected identical-text error: {err}"
        );
        assert_eq!(fs::read_to_string(dir.join("same.txt")).unwrap(), "alpha\n");

        // The identical-text guard runs before the file is touched, so a
        // missing file still reports the no-op error rather than a read error.
        let missing = engine
            .run(r#"tools.replace("missing.txt", "alpha", "alpha");"#, &caps)
            .expect_err("identical old and new text must fail before file access");
        assert!(
            missing.contains("`old_text` and `new_text` must differ"),
            "expected the identical-text error, got: {missing}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_utf8_bom_then_preserves_bom_on_write() {
        let dir = scratch_dir("replace-bom");
        fs::write(dir.join("bom.txt"), "\u{FEFF}alpha\nbeta\n").unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        engine
            .run(r#"tools.replace("bom.txt", "alpha", "omega");"#, &caps)
            .expect("replacement after the BOM must succeed");

        let persisted = fs::read_to_string(dir.join("bom.txt")).unwrap();
        assert_eq!(persisted, "\u{FEFF}omega\nbeta\n");
        assert_eq!(
            persisted.matches('\u{FEFF}').count(),
            1,
            "the BOM must remain present exactly once: {persisted:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_zero_or_empty_old_text_then_preserves_existing_error_messages() {
        let dir = scratch_dir("replace-empty-unmatched");
        fs::write(dir.join("sample.txt"), "alpha\n").unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        // Empty old_text takes precedence even when new_text is also empty.
        let empty = engine
            .run(r#"tools.replace("sample.txt", "", "");"#, &caps)
            .expect_err("empty old_text must fail");
        assert!(
            empty.contains("tools.replace(`sample.txt`): `old_text` must not be empty"),
            "unexpected empty old_text error: {empty}"
        );

        let mismatch = engine
            .run(r#"tools.replace("sample.txt", "missing", "new");"#, &caps)
            .expect_err("an unmatched old_text must fail");
        assert!(
            mismatch.contains(
                "tools.replace(`sample.txt`): `old_text` matched 0 occurrences; expected exactly 1"
            ),
            "unexpected zero-match error: {mismatch}"
        );

        assert_eq!(
            fs::read_to_string(dir.join("sample.txt")).unwrap(),
            "alpha\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_invalid_utf8_file_then_returns_read_error_without_writing() {
        let dir = scratch_dir("replace-invalid-utf8");
        let original = vec![0xFF, 0xFE, b'a', b'\n'];
        fs::write(dir.join("binary.txt"), &original).unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        let err = engine
            .run(r#"tools.replace("binary.txt", "a", "b");"#, &caps)
            .expect_err("invalid UTF-8 must fail");
        assert!(
            err.contains("tools.replace(`binary.txt`): "),
            "expected the tools.replace path prefix: {err}"
        );
        assert_eq!(fs::read(dir.join("binary.txt")).unwrap(), original);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_trailing_whitespace_difference_then_matches_via_line_trimmed_fallback()
     {
        let dir = scratch_dir("replace-fallback");
        fs::write(
            dir.join("fallback.txt"),
            "header\nfn main() {   \n    work();\t\n}\nfooter\n",
        )
        .unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        // Leading whitespace stays significant in the fallback: only trailing
        // ASCII spaces and tabs are ignored.
        let leading = engine
            .run(
                r#"tools.replace("fallback.txt", "fn main() {\nwork();\n}", "x");"#,
                &caps,
            )
            .expect_err("removing leading whitespace must not match");
        assert!(
            leading.contains("matched 0 occurrences"),
            "unexpected leading-whitespace error: {leading}"
        );

        engine
            .run(
                r#"tools.replace("fallback.txt", "fn main() {\n    work();\n}", "fn main() {\n    done();\n}");"#,
                &caps,
            )
            .expect("trailing space and tab differences must match through the fallback");

        assert_eq!(
            fs::read_to_string(dir.join("fallback.txt")).unwrap(),
            "header\nfn main() {\n    done();\n}\nfooter\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_exact_tier_match_then_skips_whitespace_fallback() {
        let dir = scratch_dir("replace-tier-precedence");
        fs::write(dir.join("tier.txt"), "alpha \nalpha\n").unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        // The exact tier finds the only "alpha " occurrence. The whitespace
        // fallback would find two "alpha" lines and reject the edit, so success
        // proves the fallback never ran.
        engine
            .run(r#"tools.replace("tier.txt", "alpha ", "beta");"#, &caps)
            .expect("the exact tier must take precedence over the whitespace fallback");

        assert_eq!(
            fs::read_to_string(dir.join("tier.txt")).unwrap(),
            "beta\nalpha\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_successful_edit_then_preserves_untouched_bytes_and_dominant_line_endings()
     {
        let dir = scratch_dir("replace-endings");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        // Mixed endings where CRLF outnumbers bare LF: replacement CRLF is kept
        // and replacement LFs become CRLF; untouched regions keep their bytes.
        fs::write(dir.join("mixed.txt"), "a\r\nb\r\nc\n").unwrap();
        engine
            .run(r#"tools.replace("mixed.txt", "b", "B1\r\nB2");"#, &caps)
            .expect("mixed-ending replacement should succeed");
        assert_eq!(
            fs::read_to_string(dir.join("mixed.txt")).unwrap(),
            "a\r\nB1\r\nB2\r\nc\n"
        );

        // A tie between CRLF and bare LF resolves to LF.
        fs::write(dir.join("tie.txt"), "first\r\nsecond\n").unwrap();
        engine
            .run(
                r#"tools.replace("tie.txt", "first", "FIRST\nSECOND");"#,
                &caps,
            )
            .expect("tie replacement should succeed");
        assert_eq!(
            fs::read_to_string(dir.join("tie.txt")).unwrap(),
            "FIRST\nSECOND\r\nsecond\n"
        );

        // A replacement carrying CRLF is normalized to the LF-dominant file.
        fs::write(dir.join("lf.txt"), "one\ntwo\n").unwrap();
        engine
            .run(r#"tools.replace("lf.txt", "one", "ONE\r\nTWO");"#, &caps)
            .expect("LF-dominant replacement should succeed");
        assert_eq!(
            fs::read_to_string(dir.join("lf.txt")).unwrap(),
            "ONE\nTWO\ntwo\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn when_replacing_text_given_read_only_capability_or_confined_path_then_rejects_mutation() {
        let dir = scratch_dir("replace-access");
        fs::write(dir.join("note.txt"), "original\n").unwrap();
        let engine = QuickJsEngine::new();

        let read_only = Capabilities::read_only(&dir);
        let denied = engine
            .run(
                r#"tools.replace("note.txt", "original", "mutated");"#,
                &read_only,
            )
            .expect_err("read-only capabilities must not expose replace");
        assert!(
            denied.starts_with("[ERROR: execute_script failed]"),
            "unexpected read-only error prefix: {denied}"
        );

        let read_write = Capabilities::read_write(&dir);
        let escaped = engine
            .run(
                r#"tools.replace("../outside.txt", "original", "mutated");"#,
                &read_write,
            )
            .expect_err("a path outside the confined root must be rejected");
        assert!(
            escaped.contains("contains `..`"),
            "unexpected confinement error: {escaped}"
        );

        assert_eq!(
            fs::read_to_string(dir.join("note.txt")).unwrap(),
            "original\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn design_phases_expose_only_read_only_bindings() {
        let dir = scratch_dir("readonly-phase");
        fs::write(dir.join("note.txt"), "original").unwrap();
        let engine = QuickJsEngine::new();

        for phase in [
            Phase::Plan,
            Phase::Spec,
            Phase::Tickets,
            Phase::Triage,
            Phase::Review,
            Phase::Summary,
        ] {
            let caps = Capabilities::for_phase(phase).with_root(&dir);
            let keys = engine
                .run("return Object.keys(tools).sort();", &caps)
                .expect("keys query should succeed");
            assert_eq!(keys, r#"["diff","grep","list","read"]"#, "phase {phase:?}");

            let write_err = engine
                .run(r#"tools.write("note.txt", "mutated");"#, &caps)
                .expect_err("write must fail in read-only phase");
            assert!(write_err.starts_with("[ERROR: execute_script failed]"));
            assert_eq!(
                fs::read_to_string(dir.join("note.txt")).unwrap(),
                "original"
            );
        }

        let code_caps = Capabilities::for_phase(Phase::Code).with_root(&dir);
        let code_keys = engine
            .run("return Object.keys(tools).sort();", &code_caps)
            .expect("keys query should succeed");
        assert_eq!(
            code_keys,
            r#"["diff","grep","list","read","replace","write"]"#
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The per-phase capability table: Phase::Diagnose alone is granted the
    /// non-writable artifact-access flag, Phase::Code alone is writable, and
    /// both flags survive re-rooting and the both-directions test builder.
    #[test]
    fn when_checking_capabilities_given_each_phase_then_only_diagnostic_allows_artifact_access() {
        let root = scratch_dir("capability-table");
        let re_rooted = root.join("re-rooted");

        let table = [
            (Phase::Plan, false, false),
            (Phase::Spec, false, false),
            (Phase::Tickets, false, false),
            (Phase::Triage, false, false),
            (Phase::Code, true, false),
            (Phase::Review, false, false),
            (Phase::Summary, false, false),
            (Phase::Diagnose, false, true),
        ];
        for (phase, writable, artifact_access) in table {
            let caps = Capabilities::for_phase(phase);
            assert_eq!(caps.writable, writable, "writable for phase {phase:?}");
            assert_eq!(
                caps.artifact_access, artifact_access,
                "artifact_access for phase {phase:?}"
            );
        }

        // The plain constructors never grant artifact access.
        let read_only = Capabilities::read_only(&root);
        assert!(!read_only.writable, "read_only must not be writable");
        assert!(
            !read_only.artifact_access,
            "read_only must not grant artifact access"
        );
        let read_write = Capabilities::read_write(&root);
        assert!(read_write.writable, "read_write must be writable");
        assert!(
            !read_write.artifact_access,
            "read_write must not grant artifact access"
        );

        // Re-rooting preserves both flags.
        let diagnostic = Capabilities::for_phase(Phase::Diagnose).with_root(&re_rooted);
        assert!(!diagnostic.writable, "the diagnostic phase is not writable");
        assert!(
            diagnostic.artifact_access,
            "the diagnostic phase reads artifacts"
        );
        assert_eq!(diagnostic.root, re_rooted);

        let code = Capabilities::for_phase(Phase::Code).with_root(&re_rooted);
        assert!(code.writable, "the code phase is writable");
        assert!(
            !code.artifact_access,
            "the code phase does not read artifacts"
        );
        assert_eq!(code.root, re_rooted);

        let enabled = Capabilities::read_only(&root)
            .with_artifact_access(true)
            .with_root(&re_rooted);
        assert!(
            !enabled.writable,
            "enabling artifact access changed write access"
        );
        assert!(
            enabled.artifact_access,
            "the enabled flag was lost on re-root"
        );
        assert_eq!(enabled.root, re_rooted);

        // The builder sets the flag to exactly the requested value, both ways,
        // on read-only and read-write capabilities, leaving writable/root alone.
        let read_only_on = Capabilities::read_only(&root).with_artifact_access(true);
        assert!(
            read_only_on.artifact_access,
            "read_only builder did not enable"
        );
        assert!(!read_only_on.writable, "the builder changed writable");
        assert_eq!(read_only_on.root, root, "the builder changed the root");

        let read_only_off = read_only_on.with_artifact_access(false);
        assert!(
            !read_only_off.artifact_access,
            "read_only builder did not disable"
        );
        assert!(!read_only_off.writable, "the builder changed writable");
        assert_eq!(read_only_off.root, root, "the builder changed the root");

        let read_write_on = Capabilities::read_write(&root).with_artifact_access(true);
        assert!(
            read_write_on.artifact_access,
            "read_write builder did not enable"
        );
        assert!(read_write_on.writable, "the builder changed writable");
        assert_eq!(read_write_on.root, root, "the builder changed the root");

        let read_write_off = read_write_on.with_artifact_access(false);
        assert!(
            !read_write_off.artifact_access,
            "read_write builder did not disable"
        );
        assert!(read_write_off.writable, "the builder changed writable");
        assert_eq!(read_write_off.root, root, "the builder changed the root");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn path_boundary_rejects_parent_traversal_absolute_paths_and_symlink_escapes() {
        let dir = scratch_dir("boundary");
        let outside = scratch_dir("outside");
        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, "secret").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_file, dir.join("escape_link")).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("escape_dir")).unwrap();
        }

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_write(&dir);

        for bad_path in ["../secret.txt", "a/../../secret.txt", "/etc/hosts"] {
            let err = engine
                .run(&format!("tools.read({bad_path:?});"), &caps)
                .expect_err("traversal or absolute path must be rejected");
            assert!(
                err.starts_with("[ERROR: execute_script failed]"),
                "path {bad_path}: {err}"
            );
        }

        #[cfg(unix)]
        {
            let link_err = engine
                .run(r#"tools.read("escape_link");"#, &caps)
                .expect_err("symlink file escape must be rejected");
            assert!(link_err.contains("escapes the project root"), "{link_err}");

            let dir_err = engine
                .run(r#"tools.write("escape_dir/pwned.txt", "no");"#, &caps)
                .expect_err("symlink dir escape must be rejected");
            assert!(dir_err.contains("escapes the project root"), "{dir_err}");
            assert!(!outside.join("pwned.txt").exists());
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn when_grep_given_ordinary_globs_ignored_files_and_no_matches_then_preserves_existing_results()
    {
        let dir = scratch_dir("git-bindings");
        init_git_repo(&dir);

        fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(dir.join("ignored.txt"), "findme in ignored\n").unwrap();
        fs::write(dir.join("a.rs"), "fn main() {\n    // findme in rust\n}\n").unwrap();
        fs::write(dir.join("b.md"), "# findme in docs\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let all_files = engine
            .run("return tools.list().sort();", &caps)
            .expect("tools.list should succeed");
        assert_eq!(all_files, r#"[".gitignore","a.rs","b.md"]"#);

        let rs_files = engine
            .run(r#"return tools.list("*.rs");"#, &caps)
            .expect("tools.list with glob should succeed");
        assert_eq!(rs_files, r#"["a.rs"]"#);

        let grep_all = engine
            .run(r#"return tools.grep("findme");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&grep_all).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "a.rs", "line": 2, "text": "    // findme in rust" },
                { "path": "b.md", "line": 1, "text": "# findme in docs" },
            ])
        );

        let grep_rs = engine
            .run(r#"return tools.grep("findme", "*.rs");"#, &caps)
            .expect("tools.grep with glob should succeed");
        let parsed_rs: serde_json::Value = serde_json::from_str(&grep_rs).unwrap();
        assert_eq!(
            parsed_rs,
            serde_json::json!([
                { "path": "a.rs", "line": 2, "text": "    // findme in rust" },
            ])
        );

        let grep_none = engine
            .run(r#"return tools.grep("definitely-not-present");"#, &caps)
            .expect("tools.grep with no match should return empty array");
        assert_eq!(grep_none, "[]");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Maximum-limit boundary: more matching lines than the public cap still
    /// yield exactly the first `GREP_MATCH_LIMIT` records in Git order, each
    /// keeping the `{ path, line, text }` shape, while an empty pattern and a
    /// parent-traversal glob remain errors.
    #[test]
    fn when_grepping_files_given_more_than_one_thousand_matches_then_returns_first_one_thousand() {
        assert_eq!(
            GREP_MATCH_LIMIT, 1_000,
            "the public match cap must be 1,000"
        );

        let dir = scratch_dir("grep-match-limit");
        init_git_repo(&dir);

        let total = GREP_MATCH_LIMIT + 1;
        let body: String = (1..=total)
            .map(|line| format!("needle line {line}\n"))
            .collect();
        fs::write(dir.join("many.txt"), body).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let summary = engine
            .run(
                r#"
                const matches = tools.grep("needle");
                const last = matches[matches.length - 1];
                return {
                    count: matches.length,
                    firstPath: matches[0].path,
                    firstLine: matches[0].line,
                    firstText: matches[0].text,
                    lastPath: last.path,
                    lastLine: last.line,
                    lastText: last.text,
                    beyondCap: matches.filter((match) => match.line === 1001).length,
                };
                "#,
                &caps,
            )
            .expect("tools.grep over the limit should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&summary).unwrap();

        assert_eq!(
            parsed["count"],
            serde_json::json!(GREP_MATCH_LIMIT),
            "the result count must be capped: {summary}"
        );
        assert!(
            parsed["count"].as_u64().unwrap() <= GREP_MATCH_LIMIT as u64,
            "the result count must never exceed the cap: {summary}"
        );
        assert_eq!(parsed["firstPath"], serde_json::json!("many.txt"));
        assert_eq!(parsed["firstLine"], serde_json::json!(1));
        assert_eq!(parsed["firstText"], serde_json::json!("needle line 1"));
        assert_eq!(parsed["lastPath"], serde_json::json!("many.txt"));
        assert_eq!(parsed["lastLine"], serde_json::json!(1_000));
        assert_eq!(parsed["lastText"], serde_json::json!("needle line 1000"));
        assert_eq!(
            parsed["beyondCap"],
            serde_json::json!(0),
            "the line past the cap must not be returned: {summary}"
        );

        let empty = engine
            .run(r#"return tools.grep("");"#, &caps)
            .expect_err("an empty pattern must stay an error");
        assert!(
            empty.contains("`pattern` must not be empty"),
            "the existing empty-pattern error must be preserved: {empty}"
        );

        let traversal = engine
            .run(r#"return tools.grep("needle", "../outside/*.txt");"#, &caps)
            .expect_err("a parent-traversal glob must stay an error");
        assert!(
            traversal.contains("may not reference parent or root directories"),
            "the existing traversal glob error must be preserved: {traversal}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Core entry-point behavior: a matched line longer than the public line
    /// cap is retained as the longest UTF-8 prefix that fits and carries the
    /// exact additive omission marker, while `path` and `line` are
    /// preserved. The multi-byte line stops on a character boundary even
    /// though a three-byte character crosses the 2,000-byte limit.
    #[test]
    fn when_grepping_files_given_line_over_two_thousand_bytes_then_truncates_matched_line_on_utf8_boundary()
     {
        assert_eq!(
            GREP_LINE_MAX_BYTES, 2_000,
            "the public per-line cap must be 2,000 bytes"
        );

        let dir = scratch_dir("grep-line-cap-over");
        init_git_repo(&dir);

        let ascii_line = format!("needle {}", "a".repeat(3_000));
        assert_eq!(ascii_line.len(), 3_007, "the ASCII fixture is over the cap");
        fs::write(dir.join("ascii.txt"), format!("{ascii_line}\n")).unwrap();

        let multibyte_prefix = format!("needle {}", "b".repeat(1_992));
        assert_eq!(multibyte_prefix.len(), 1_999);
        let multibyte_line = format!("{multibyte_prefix}€{}", "c".repeat(100));
        assert_eq!(multibyte_line.len(), 2_102);
        fs::write(dir.join("unicode.txt"), format!("{multibyte_line}\n")).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let ascii = engine
            .run(r#"return tools.grep("needle", "ascii.txt");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&ascii).unwrap();
        let ascii_prefix = format!("needle {}", "a".repeat(1_993));
        let expected_ascii =
            format!("{ascii_prefix}... [line truncated to 2000 bytes; +1007 bytes]");
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "ascii.txt", "line": 1, "text": expected_ascii },
            ]),
            "an over-limit ASCII line keeps its path and line and gains the exact marker: {ascii}"
        );

        let unicode = engine
            .run(r#"return tools.grep("needle", "unicode.txt");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed_unicode: serde_json::Value = serde_json::from_str(&unicode).unwrap();
        let expected_unicode =
            format!("{multibyte_prefix}... [line truncated to 2000 bytes; +103 bytes]");
        assert_eq!(
            parsed_unicode,
            serde_json::json!([
                { "path": "unicode.txt", "line": 1, "text": expected_unicode },
            ]),
            "a multi-byte line retains a valid prefix of 1,999 bytes: {unicode}"
        );
        assert_eq!(
            parsed_unicode[0]["text"].as_str().unwrap().len(),
            expected_unicode.len(),
            "the retained prefix stops before the character crossing the limit"
        );
        assert_eq!(
            expected_unicode.len(),
            1_999 + "... [line truncated to 2000 bytes; +103 bytes]".len()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Empty/zero and malformed boundaries: a search with no match is still an
    /// empty array, and an empty pattern still fails with the established
    /// error, even when a run artifact contains the pattern.
    #[test]
    fn when_grepping_files_given_no_matches_or_empty_pattern_then_preserves_existing_results_and_error()
     {
        let dir = scratch_dir("grep-no-match-empty-pattern");
        init_git_repo(&dir);
        fs::write(dir.join("ordinary.md"), "# nothing to find here\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(
            dir.join(".ejaj/run/handoff.md"),
            "needle only in artifact\n",
        )
        .unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let no_matches = engine
            .run(r#"return tools.grep("needle");"#, &caps)
            .expect("a no-match search is an empty array");
        assert_eq!(no_matches, "[]");

        let empty = engine
            .run(r#"return tools.grep("");"#, &caps)
            .expect_err("an empty pattern stays an error");
        assert!(
            empty.starts_with("[ERROR: execute_script failed]"),
            "the error keeps its established shape: {empty}"
        );
        assert!(
            empty.contains("`pattern` must not be empty"),
            "the empty-pattern error is unchanged: {empty}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Maximum boundary: a matched line of exactly 2,000 UTF-8 bytes is
    /// returned unchanged and carries no truncation marker.
    #[test]
    fn when_grepping_files_given_line_exactly_two_thousand_bytes_then_returns_unmarked_text() {
        let dir = scratch_dir("grep-line-cap-exact");
        init_git_repo(&dir);
        let exactly = format!("needle {}", "e".repeat(1_993));
        assert_eq!(exactly.len(), 2_000);
        fs::write(dir.join("exact.txt"), format!("{exactly}\n")).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(r#"return tools.grep("needle");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "exact.txt", "line": 1, "text": exactly },
            ])
        );
        assert!(
            !parsed[0]["text"].as_str().unwrap().contains("truncated"),
            "a line at the cap is not marked: {out}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Contract/invariant: each returned record is capped on its own, in the
    /// exact Git order, while the `{ path, line, text }` fields stay stable.
    #[test]
    fn when_grepping_files_given_multiple_long_matches_then_caps_each_line_and_preserves_git_order()
    {
        let dir = scratch_dir("grep-line-cap-multiple");
        init_git_repo(&dir);

        let first = format!("needle {}", "a".repeat(2_493));
        assert_eq!(first.len(), 2_500);
        let second = format!("needle {}", "b".repeat(2_993));
        assert_eq!(second.len(), 3_000);
        fs::write(dir.join("a.txt"), format!("{first}\n{second}\n")).unwrap();

        let exact = format!("needle {}", "c".repeat(1_993));
        assert_eq!(exact.len(), 2_000);
        fs::write(dir.join("b.txt"), format!("{exact}\nneedle short\n")).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(r#"return tools.grep("needle");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        let first_prefix = format!("needle {}", "a".repeat(1_993));
        let expected_first =
            format!("{first_prefix}... [line truncated to 2000 bytes; +500 bytes]");
        let second_prefix = format!("needle {}", "b".repeat(1_993));
        let expected_second =
            format!("{second_prefix}... [line truncated to 2000 bytes; +1000 bytes]");
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "a.txt", "line": 1, "text": expected_first },
                { "path": "a.txt", "line": 2, "text": expected_second },
                { "path": "b.txt", "line": 1, "text": exact },
                { "path": "b.txt", "line": 2, "text": "needle short" },
            ]),
            "each line is capped independently in Git order: {out}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Malformed/invalid payload boundary: traversal and absolute globs are
    /// rejected before `git grep` runs.
    #[test]
    fn when_grepping_files_given_invalid_glob_then_rejects_traversal() {
        let dir = scratch_dir("grep-invalid-glob");
        init_git_repo(&dir);
        fs::write(dir.join("ordinary.txt"), "needle here\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let traversal = engine
            .run(r#"return tools.grep("needle", "../outside/*.txt");"#, &caps)
            .expect_err("a parent-traversal glob must be rejected");
        assert!(
            traversal.starts_with("[ERROR: execute_script failed]"),
            "unexpected error shape: {traversal}"
        );
        assert!(
            traversal.contains("may not reference parent or root directories"),
            "the traversal glob must name its rejection: {traversal}"
        );

        let absolute = engine
            .run(r#"return tools.grep("needle", "/etc/*.txt");"#, &caps)
            .expect_err("an absolute glob must be rejected");
        assert!(
            absolute.contains("must be relative to the project root"),
            "the absolute glob must name its rejection: {absolute}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression: the existing grep contracts survive the line cap -- empty
    /// pattern errors, null and omitted globs search the same tree, glob
    /// validation still rejects traversal, `.ejaj/` artifacts stay filtered,
    /// and the result count remains capped at 1,000.
    #[test]
    fn when_grepping_files_given_empty_pattern_null_or_omitted_glob_and_path_filters_then_preserves_existing_contracts()
     {
        let dir = scratch_dir("grep-existing-contracts");
        init_git_repo(&dir);
        fs::write(dir.join("a.rs"), "fn main() {}\n// findme in rust\n").unwrap();
        fs::write(dir.join("b.md"), "# findme in docs\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(dir.join(".ejaj/run/handoff.md"), "findme in artifact\n").unwrap();
        let many: String = (1..=1_001)
            .map(|line| format!("needle line {line}\n"))
            .collect();
        fs::write(dir.join("many.txt"), many).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let omitted = engine
            .run(r#"return tools.grep("findme");"#, &caps)
            .expect("tools.grep without a glob should succeed");
        let parsed_omitted: serde_json::Value = serde_json::from_str(&omitted).unwrap();
        assert_eq!(
            parsed_omitted,
            serde_json::json!([
                { "path": "a.rs", "line": 2, "text": "// findme in rust" },
                { "path": "b.md", "line": 1, "text": "# findme in docs" },
            ]),
            "run artifacts stay filtered from the whole-tree search: {omitted}"
        );

        let null_glob = engine
            .run(r#"return tools.grep("findme", null);"#, &caps)
            .expect("a null glob should behave like an omitted glob");
        assert_eq!(null_glob, omitted, "a null glob changes nothing");

        let narrowed = engine
            .run(r#"return tools.grep("findme", "*.rs");"#, &caps)
            .expect("an ordinary glob should narrow the search");
        let parsed_narrowed: serde_json::Value = serde_json::from_str(&narrowed).unwrap();
        assert_eq!(
            parsed_narrowed,
            serde_json::json!([
                { "path": "a.rs", "line": 2, "text": "// findme in rust" },
            ])
        );

        let artifact_glob = engine
            .run(r#"return tools.grep("findme", ".ejaj/**");"#, &caps)
            .expect("an explicit artifact glob should succeed");
        assert_eq!(artifact_glob, "[]", "an artifact glob reveals nothing");

        let empty = engine
            .run(r#"return tools.grep("");"#, &caps)
            .expect_err("an empty pattern stays an error");
        assert!(
            empty.contains("`pattern` must not be empty"),
            "the empty-pattern error is unchanged: {empty}"
        );

        let invalid = engine
            .run(r#"return tools.grep("findme", "../outside/*.txt");"#, &caps)
            .expect_err("a traversal glob stays an error");
        assert!(
            invalid.contains("may not reference parent or root directories"),
            "the glob-validation error is unchanged: {invalid}"
        );

        let limited = engine
            .run(
                r#"
                const matches = tools.grep("needle");
                return {
                    count: matches.length,
                    firstLine: matches[0].line,
                    firstText: matches[0].text,
                    lastLine: matches[matches.length - 1].line,
                };
                "#,
                &caps,
            )
            .expect("tools.grep over the limit should succeed");
        let parsed_limited: serde_json::Value = serde_json::from_str(&limited).unwrap();
        assert_eq!(parsed_limited["count"], serde_json::json!(1_000));
        assert_eq!(parsed_limited["firstLine"], serde_json::json!(1));
        assert_eq!(
            parsed_limited["firstText"],
            serde_json::json!("needle line 1")
        );
        assert_eq!(parsed_limited["lastLine"], serde_json::json!(1_000));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_is_truncated_at_the_cap_without_splitting_utf8() {
        let dir = scratch_dir("output-cap");
        let engine = QuickJsEngine::new().with_output_limit(512);
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(r#"console.log("x".repeat(5000));"#, &caps)
            .expect("script should succeed");
        assert!(
            out.len() <= 512,
            "the complete output including its marker must stay within the cap: {}",
            out.len()
        );
        assert!(
            out.contains("[script output truncated to 512 bytes;"),
            "unexpected output: {out:?}"
        );
        assert!(
            out.contains("filter results in JavaScript"),
            "the marker must advise filtering in JavaScript: {out:?}"
        );

        let source = format!("{}€", "a".repeat(511));
        let utf8 = cap_script_output(source.clone(), 512);
        assert!(
            utf8.len() <= 512,
            "the marker must fit inside the cap: {}",
            utf8.len()
        );
        let marker_start = utf8
            .find("\n[script output truncated")
            .expect("the truncation marker is present");
        let kept = &utf8[..marker_start];
        let omitted = source.len() - kept.len();
        assert!(
            kept.chars().all(|c| c == 'a'),
            "the cut split a character: {kept:?}"
        );
        assert!(
            utf8[marker_start..].contains(&format!("{omitted} bytes omitted")),
            "{utf8:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression: output exactly at the configured cap passes through the
    /// real script engine byte for byte, with no truncation marker.
    #[test]
    fn when_execute_script_given_output_at_limit_then_returns_unchanged_text() {
        let dir = scratch_dir("execute-script-at-limit");
        let engine = QuickJsEngine::new().with_output_limit(512);
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(r#"console.log("a".repeat(512));"#, &caps)
            .expect("the script should succeed");

        assert_eq!(out, "a".repeat(512));
        assert!(
            !out.contains("truncated"),
            "output at the cap must not be truncated: {out:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Minimum valid boundary: output exactly at the production cap is handed
    /// back unchanged by the real engine, with no truncation marker at all.
    #[test]
    fn when_execute_script_given_output_exactly_at_limit_then_returns_unchanged_text() {
        let dir = scratch_dir("execute-script-exactly-at-limit");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(
                &format!(r#"return "a".repeat({OUTPUT_LIMIT_BYTES});"#),
                &caps,
            )
            .expect("the script should succeed");

        assert_eq!(out, "a".repeat(OUTPUT_LIMIT_BYTES));
        assert!(
            !out.contains("truncated"),
            "output exactly at the cap must not be truncated: {out:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The upper boundary: one byte more than the cap is truncated, the marker
    /// reports the exact number of source bytes the model did not see, and the
    /// whole returned value -- marker included -- stays within the cap.
    #[test]
    fn when_script_output_given_over_limit_text_then_reports_exact_omitted_bytes_within_limit() {
        let text = "a".repeat(OUTPUT_LIMIT_BYTES + 100);
        let output = cap_script_output(text.clone(), OUTPUT_LIMIT_BYTES);

        assert!(
            output.len() <= OUTPUT_LIMIT_BYTES,
            "the returned script output is {} bytes, over the {OUTPUT_LIMIT_BYTES}-byte cap",
            output.len()
        );
        let marker_start = output
            .find("\n[script output truncated")
            .expect("the truncation marker is present");
        let kept = &output[..marker_start];
        let omitted = text.len() - kept.len();
        assert!(
            output[marker_start..].contains(&format!("{omitted} bytes omitted")),
            "the marker must report the exact {omitted} omitted source bytes: {}",
            &output[marker_start..]
        );
        assert!(
            output[marker_start..].contains("filter results in JavaScript"),
            "the marker must advise filtering in JavaScript: {}",
            &output[marker_start..]
        );
    }

    /// Maximum limit / upper boundary: multibyte output above the cap is cut on
    /// a character boundary, never splitting a euro sign or introducing a
    /// replacement character, and the marker reports the exact omitted source
    /// bytes together with the JavaScript-filtering advice.
    #[test]
    fn when_execute_script_given_multibyte_output_above_limit_then_truncates_on_character_boundary_with_exact_omitted_bytes()
     {
        let dir = scratch_dir("oversized-multibyte");
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);
        let source = "€".repeat(12000);

        let out = engine
            .run(r#"return "€".repeat(12000);"#, &caps)
            .expect("the script should succeed");

        assert!(
            out.len() <= OUTPUT_LIMIT_BYTES,
            "the returned script output is {} bytes, over the {OUTPUT_LIMIT_BYTES}-byte cap",
            out.len()
        );
        assert!(
            !out.contains('\u{FFFD}'),
            "a valid output path must not introduce a replacement character: {out:?}"
        );
        let marker_start = out
            .find("\n[script output truncated")
            .expect("the marker splits the content");
        let content = &out[..marker_start];
        let omitted = source.len() - content.len();
        assert!(
            content.chars().all(|c| c == '€'),
            "the retained content must stay on a UTF-8 character boundary: {content:?}"
        );
        assert!(
            out[marker_start..].contains(&format!("{omitted} bytes omitted")),
            "the marker must report the exact {omitted} omitted source bytes: {}",
            &out[marker_start..]
        );
        assert!(
            out[marker_start..].contains("filter results in JavaScript"),
            "the truncation marker must advise filtering in JavaScript: {out:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_limit_memory_limit_and_deadline_are_enforced() {
        let dir = scratch_dir("limits");
        let caps = Capabilities::read_only(&dir);

        let small_source_engine = QuickJsEngine::new().with_source_limit(16);
        let source_err = small_source_engine
            .run("const too_long_program = 1234567890;", &caps)
            .expect_err("oversized source must be rejected");
        assert!(source_err.contains("exceeds the 16-byte source limit"));

        let small_mem_engine = QuickJsEngine::new().with_memory_limit(2 * 1024 * 1024);
        let mem_err = small_mem_engine
            .run(
                "const big = 'x'.repeat(10 * 1024 * 1024); return big.length;",
                &caps,
            )
            .expect_err("memory limit breach must fail");
        assert!(
            mem_err.contains("memory limit"),
            "unexpected memory error: {mem_err}"
        );

        let short_deadline_engine = QuickJsEngine::new().with_deadline(Duration::from_millis(20));
        let timeout_err = short_deadline_engine
            .run("while (true) {}", &caps)
            .expect_err("infinite loop must be interrupted by deadline");
        assert!(
            timeout_err.contains("wall-clock deadline"),
            "unexpected timeout error: {timeout_err}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The triage pass is read-only: its capabilities expose the four
    /// inspection bindings and no writable one, so a write or a replace is the
    /// forbidden boundary the pass actually hits -- and the file it names is
    /// left exactly as it was.
    #[test]
    fn when_inspecting_repository_given_triage_phase_then_rejects_write_and_replace() {
        let dir = scratch_dir("triage-readonly");
        fs::write(dir.join("note.txt"), "original").unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::for_phase(Phase::Triage).with_root(&dir);

        let keys = engine
            .run("return Object.keys(tools).sort();", &caps)
            .expect("the keys query should succeed");
        assert_eq!(keys, r#"["diff","grep","list","read"]"#);
        assert!(!caps.writable, "the triage phase must be read-only");

        let inspection = engine
            .run("return tools.read(\"note.txt\");", &caps)
            .expect("the read-only bindings stay available");
        assert_eq!(inspection, "original");

        for code in [
            r#"tools.write("note.txt", "mutated");"#,
            r#"tools.replace("note.txt", "original", "mutated");"#,
        ] {
            let error = engine
                .run(code, &caps)
                .expect_err("a writable binding must be refused in the triage phase");
            assert!(
                error.starts_with("[ERROR: execute_script failed]"),
                "unexpected error shape: {error}"
            );
            assert!(
                error.contains("not a function"),
                "the binding must not exist at all: {error}"
            );
            assert_eq!(
                fs::read_to_string(dir.join("note.txt")).unwrap(),
                "original"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    // -- Discovery bindings: run artifacts stay invisible to list and grep

    /// Core entry-point behavior at the minimum valid boundary: with no caller
    /// glob, a repository that has no root ignore rule for `.ejaj/` still
    /// hides its run artifacts from listing and search, while ordinary tracked
    /// and untracked files remain visible and grep keeps its
    /// `{path, line, text}` shape.
    #[test]
    fn when_discovering_files_given_no_glob_then_returns_ordinary_files_and_matches() {
        let dir = scratch_dir("discovery-unignored-artifacts");
        init_git_repo(&dir);
        fs::write(dir.join("guide.rs"), "// findme in tracked rust\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(dir.join("notes.md"), "# findme in untracked docs\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run/tools-output")).unwrap();
        fs::write(dir.join(".ejaj/run/handoff.md"), "findme in handoff\n").unwrap();
        fs::write(
            dir.join(".ejaj/run/tools-output/step-1-call-1.log"),
            "findme in spill\n",
        )
        .unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let listed = engine
            .run("return tools.list().sort();", &caps)
            .expect("tools.list should succeed");
        assert_eq!(
            listed, r#"["guide.rs","notes.md"]"#,
            "ordinary tracked and untracked files must stay visible"
        );

        let grepped = engine
            .run(r#"return tools.grep("findme");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&grepped).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "guide.rs", "line": 1, "text": "// findme in tracked rust" },
                { "path": "notes.md", "line": 1, "text": "# findme in untracked docs" },
            ]),
            "grep must omit run artifacts and keep its {{path, line, text}} shape: {grepped}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Maximum limit / upper boundary: the deepest normal spill path remains
    /// directly readable through the read binding, byte for byte, even though
    /// discovery hides it.
    #[test]
    fn when_reading_spill_given_known_ejaj_path_then_returns_contents() {
        let dir = scratch_dir("read-spill-artifact");
        let spill = ".ejaj/2026-01-02T03-04-05/tools-output/step-12-call-3.log";
        fs::create_dir_all(dir.join(".ejaj/2026-01-02T03-04-05/tools-output")).unwrap();
        let contents = "raw stdout\nraw stderr\nno trailing newline";
        fs::write(dir.join(spill), contents).unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let read = engine
            .run(&format!("return tools.read({spill:?});"), &caps)
            .expect("a spill file inside the project root stays readable");
        assert_eq!(
            read, contents,
            "the spill contents must be returned exactly"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Empty/zero boundary: a search whose pattern matches nothing is still an
    /// empty array, not an error and not an artifact-only result.
    #[test]
    fn when_searching_files_given_pattern_without_matches_then_returns_empty_array() {
        let dir = scratch_dir("grep-no-match");
        init_git_repo(&dir);
        fs::write(dir.join("ordinary.md"), "# nothing to find here\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(
            dir.join(".ejaj/run/handoff.md"),
            "findme only in artifact\n",
        )
        .unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(r#"return tools.grep("definitely-not-present");"#, &caps)
            .expect("tools.grep with no match should return an empty array");
        assert_eq!(out, "[]");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Empty payload boundary: an empty pattern keeps the existing error.
    #[test]
    fn when_searching_files_given_empty_pattern_then_returns_existing_error() {
        let dir = scratch_dir("grep-empty-pattern");
        init_git_repo(&dir);
        fs::write(dir.join("ordinary.md"), "# content\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let error = engine
            .run(r#"return tools.grep("");"#, &caps)
            .expect_err("an empty pattern must fail");
        assert!(
            error.starts_with("[ERROR: execute_script failed]"),
            "unexpected error shape: {error}"
        );
        assert!(
            error.contains("`pattern` must not be empty"),
            "the existing empty-pattern error must be preserved: {error}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Core entry-point behavior: a colon in the path and in the matched text
    /// is never a field separator, so an ordinary search returns the exact
    /// `{ path, line, text }` record for the one matching line.
    #[test]
    fn when_searching_files_given_colon_in_path_then_returns_exact_match() {
        let dir = scratch_dir("grep-colon-path");
        init_git_repo(&dir);
        fs::create_dir_all(dir.join("subdir")).unwrap();
        fs::write(
            dir.join("subdir/with:colon.txt"),
            "ignored\nneedle: matched text\n",
        )
        .unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let out = engine
            .run(r#"return tools.grep("needle");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "subdir/with:colon.txt", "line": 2, "text": "needle: matched text" },
            ]),
            "colons in the path or text must not be field separators: {out}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Malformed/invalid payload boundary: an explicit glob that names
    /// `.ejaj/` cannot reveal artifacts, while an ordinary glob keeps working.
    #[test]
    fn when_searching_files_given_explicit_ejaj_glob_then_omits_artifacts() {
        let dir = scratch_dir("grep-artifact-glob");
        init_git_repo(&dir);
        fs::create_dir_all(dir.join(".ejaj/run/tools-output")).unwrap();
        fs::write(dir.join(".ejaj/run/handoff.md"), "findme in handoff\n").unwrap();
        fs::write(
            dir.join(".ejaj/run/tools-output/step-1-call-1.log"),
            "findme in spill\n",
        )
        .unwrap();
        fs::write(dir.join("ordinary.md"), "# findme ordinary\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        for glob in [
            ".ejaj",
            ".ejaj/**",
            ".ejaj/*",
            ".ejaj/**/*.md",
            ".ejaj/**/*.log",
        ] {
            let out = engine
                .run(&format!(r#"return tools.grep("findme", {glob:?});"#), &caps)
                .expect("grep with an explicit artifact glob should succeed");
            assert_eq!(out, "[]", "the glob `{glob}` must not reveal run artifacts");
        }

        let ordinary = engine
            .run(r#"return tools.grep("findme", "*.md");"#, &caps)
            .expect("an ordinary glob should keep working");
        let parsed: serde_json::Value = serde_json::from_str(&ordinary).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "ordinary.md", "line": 1, "text": "# findme ordinary" },
            ])
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Malformed/invalid payload boundary: an explicit glob that names
    /// `.ejaj/` cannot reveal artifacts through listing, while an ordinary glob
    /// keeps working.
    #[test]
    fn when_listing_files_given_explicit_ejaj_glob_then_omits_artifacts() {
        let dir = scratch_dir("list-artifact-glob");
        init_git_repo(&dir);
        fs::create_dir_all(dir.join(".ejaj/run/tools-output")).unwrap();
        fs::write(dir.join(".ejaj/run/handoff.md"), "handoff\n").unwrap();
        fs::write(
            dir.join(".ejaj/run/tools-output/step-1-call-1.log"),
            "spill\n",
        )
        .unwrap();
        fs::write(dir.join("ordinary.md"), "# ordinary\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        for glob in [".ejaj", ".ejaj/**", ".ejaj/*", ".ejaj/**/*.log"] {
            let out = engine
                .run(&format!("return tools.list({glob:?});"), &caps)
                .expect("listing with an explicit artifact glob should succeed");
            assert_eq!(out, "[]", "the glob `{glob}` must not reveal run artifacts");
        }

        let ordinary = engine
            .run(r#"return tools.list("*.md");"#, &caps)
            .expect("an ordinary glob should keep working");
        assert_eq!(ordinary, r#"["ordinary.md"]"#);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Contract and invariant check at the minimum valid boundary: the filter
    /// covers tracked artifacts as well as untracked ones, without relying on
    /// any ignore rule, and only ordinary files are returned.
    #[test]
    fn when_discovering_files_given_tracked_and_untracked_ejaj_paths_then_returns_only_ordinary_files()
     {
        let dir = scratch_dir("discovery-tracked-artifacts");
        init_git_repo(&dir);
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(
            dir.join(".ejaj/run/handoff.md"),
            "findme tracked artifact\n",
        )
        .unwrap();
        fs::write(dir.join("tracked.md"), "findme tracked ordinary\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        let tracked = Command::new("git")
            .current_dir(&dir)
            .args(["ls-files"])
            .output()
            .expect("git is installed and runs");
        assert!(tracked.status.success(), "`git ls-files` failed");
        assert!(
            String::from_utf8_lossy(&tracked.stdout).contains(".ejaj/run/handoff.md"),
            "the artifact must be tracked for this test to prove the filter"
        );

        fs::write(
            dir.join(".ejaj/run/spill.log"),
            "findme untracked artifact\n",
        )
        .unwrap();
        fs::write(dir.join("untracked.md"), "findme untracked ordinary\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let listed = engine
            .run("return tools.list().sort();", &caps)
            .expect("tools.list should succeed");
        assert_eq!(listed, r#"["tracked.md","untracked.md"]"#);

        let grepped = engine
            .run(r#"return tools.grep("findme");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&grepped).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": "tracked.md", "line": 1, "text": "findme tracked ordinary" },
                { "path": "untracked.md", "line": 1, "text": "findme untracked ordinary" },
            ])
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression at the empty and minimum boundaries: artifact access widens
    /// only the explicit artifact globs. With no glob and with the minimum
    /// ordinary `*.md` glob, listing and search still hide every run artifact,
    /// the change set still carries only ordinary tracked and untracked
    /// changes, and a read-only capability keeps the pre-existing exclusion for
    /// every explicit `.ejaj` glob.
    #[test]
    fn when_discovering_files_given_ordinary_or_omitted_glob_then_still_omits_artifacts() {
        let dir = scratch_dir("artifact-access-no-widening");
        init_git_repo(&dir);
        fs::write(dir.join(".gitignore"), ".ejaj/\n").unwrap();
        fs::write(dir.join("tracked.md"), "findme in tracked ordinary\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        fs::write(
            dir.join("tracked.md"),
            "findme in tracked ordinary\nordinary change\n",
        )
        .unwrap();
        fs::write(dir.join("notes.md"), "# findme in untracked ordinary\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run/tools-output")).unwrap();
        fs::write(
            dir.join(".ejaj/run/handoff.md"),
            "findme in artifact handoff\n",
        )
        .unwrap();
        fs::write(
            dir.join(".ejaj/run/tools-output/step-1-call-1.log"),
            "findme in artifact spill\n",
        )
        .unwrap();

        let engine = QuickJsEngine::new();
        let enabled = Capabilities::read_only(&dir).with_artifact_access(true);

        let listed_all = engine
            .run("return tools.list().sort();", &enabled)
            .expect("tools.list with no glob should succeed");
        assert_eq!(listed_all, r#"[".gitignore","notes.md","tracked.md"]"#);

        let listed_md = engine
            .run(r#"return tools.list("*.md").sort();"#, &enabled)
            .expect("tools.list with an ordinary glob should succeed");
        assert_eq!(listed_md, r#"["notes.md","tracked.md"]"#);

        let expected_matches = serde_json::json!([
            { "path": "notes.md", "line": 1, "text": "# findme in untracked ordinary" },
            { "path": "tracked.md", "line": 1, "text": "findme in tracked ordinary" },
        ]);
        for code in [
            r#"return tools.grep("findme");"#,
            r#"return tools.grep("findme", "*.md");"#,
        ] {
            let found = engine
                .run(code, &enabled)
                .expect("tools.grep should succeed");
            let parsed: serde_json::Value = serde_json::from_str(&found).unwrap();
            assert_eq!(
                parsed, expected_matches,
                "artifact access widened `{code}`: {found}"
            );
        }

        let diff = engine
            .run("return tools.diff();", &enabled)
            .expect("tools.diff should succeed");
        assert!(
            diff.contains("tracked.md") && diff.contains("+ordinary change"),
            "the ordinary tracked change is missing: {diff}"
        );
        assert!(
            diff.contains("notes.md") && diff.contains("+# findme in untracked ordinary"),
            "the ordinary untracked file is missing: {diff}"
        );
        for artifact in [
            ".ejaj",
            "handoff.md",
            "artifact handoff",
            "step-1-call-1.log",
            "artifact spill",
        ] {
            assert!(
                !diff.contains(artifact),
                "artifact access leaked `{artifact}` into tools.diff: {diff}"
            );
        }

        let read_only = Capabilities::read_only(&dir);
        for glob in [
            ".ejaj",
            ".ejaj/**",
            ".ejaj/*",
            ".ejaj/**/*.md",
            ".ejaj/**/*.log",
        ] {
            let listed = engine
                .run(&format!("return tools.list({glob:?});"), &read_only)
                .expect("listing with an explicit artifact glob should succeed");
            assert_eq!(
                listed, "[]",
                "read-only tools.list({glob:?}) revealed artifacts"
            );

            let found = engine
                .run(
                    &format!(r#"return tools.grep("findme", {glob:?});"#),
                    &read_only,
                )
                .expect("searching with an explicit artifact glob should succeed");
            assert_eq!(
                found, "[]",
                "read-only tools.grep(findme, {glob:?}) revealed artifacts"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Unauthorized/forbidden boundary: the diagnostic phase exposes exactly the
    /// four read-only bindings, so the writable ones do not exist at all and no
    /// file is changed by the attempt.
    #[test]
    fn when_inspecting_repository_given_diagnostic_phase_then_exposes_only_read_only_bindings() {
        let dir = scratch_dir("diagnose-readonly");
        fs::write(dir.join("note.txt"), "original").unwrap();
        let engine = QuickJsEngine::new();
        let caps = Capabilities::for_phase(Phase::Diagnose).with_root(&dir);

        assert!(!caps.writable, "the diagnostic phase must be read-only");
        assert!(
            caps.artifact_access,
            "the diagnostic phase must carry artifact access"
        );

        let keys = engine
            .run("return Object.keys(tools).sort();", &caps)
            .expect("the keys query should succeed");
        assert_eq!(keys, r#"["diff","grep","list","read"]"#);

        let inspection = engine
            .run(r#"return tools.read("note.txt");"#, &caps)
            .expect("tools.read stays available");
        assert_eq!(inspection, "original");

        for code in [
            r#"tools.write("note.txt", "mutated");"#,
            r#"tools.replace("note.txt", "original", "mutated");"#,
        ] {
            let error = engine
                .run(code, &caps)
                .expect_err("a writable binding must be refused in the diagnostic phase");
            assert!(
                error.starts_with("[ERROR: execute_script failed]"),
                "unexpected error shape: {error}"
            );
            assert!(
                error.contains("not a function"),
                "the binding must not exist at all: {error}"
            );
            assert_eq!(
                fs::read_to_string(dir.join("note.txt")).unwrap(),
                "original"
            );
            let inspection = engine
                .run(r#"return tools.read("note.txt");"#, &caps)
                .expect("tools.read stays available after the refused mutation");
            assert_eq!(inspection, "original");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Unauthorized/forbidden boundary: a read that leaves the project root is
    /// still rejected, while the in-root spill read above stays direct.
    #[test]
    fn when_reading_files_given_path_outside_project_root_then_rejects_access() {
        let dir = scratch_dir("read-outside-root");
        let outside = scratch_dir("read-outside-root-secret");
        fs::write(outside.join("secret.txt"), "secret\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        for bad_path in ["../secret.txt", "nested/../../secret.txt"] {
            let error = engine
                .run(&format!("tools.read({bad_path:?});"), &caps)
                .expect_err("a parent traversal must be rejected");
            assert!(
                error.starts_with("[ERROR: execute_script failed]"),
                "path {bad_path}: {error}"
            );
            assert!(
                error.contains(".."),
                "the error must name the traversal for {bad_path}: {error}"
            );
        }

        let absolute = outside.join("secret.txt");
        let absolute = absolute.to_string_lossy().to_string();
        let error = engine
            .run(&format!("tools.read({absolute:?});"), &caps)
            .expect_err("an absolute path must be rejected");
        assert!(
            error.contains("must be relative to the project root"),
            "unexpected absolute-path error: {error}"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    /// Regression at the empty/zero boundary: ordinary list and grep globs keep
    /// their existing results and public result shapes.
    #[test]
    fn when_discovering_files_given_ordinary_globs_then_preserves_existing_results() {
        let dir = scratch_dir("discovery-ordinary-globs");
        init_git_repo(&dir);
        fs::write(dir.join("a.rs"), "fn main() {\n    // findme in rust\n}\n").unwrap();
        fs::write(dir.join("b.md"), "# findme in docs\n").unwrap();
        fs::write(dir.join("notes.txt"), "findme in notes\n").unwrap();

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir);

        let listed_rs = engine
            .run(r#"return tools.list("*.rs");"#, &caps)
            .expect("tools.list with a glob should succeed");
        assert_eq!(listed_rs, r#"["a.rs"]"#);

        let listed_md = engine
            .run(r#"return tools.list("*.md");"#, &caps)
            .expect("tools.list with a glob should succeed");
        assert_eq!(listed_md, r#"["b.md"]"#);

        let grepped_rs = engine
            .run(r#"return tools.grep("findme", "*.rs");"#, &caps)
            .expect("tools.grep with a glob should succeed");
        let parsed_rs: serde_json::Value = serde_json::from_str(&grepped_rs).unwrap();
        assert_eq!(
            parsed_rs,
            serde_json::json!([
                { "path": "a.rs", "line": 2, "text": "    // findme in rust" },
            ])
        );

        let grepped_all = engine
            .run(r#"return tools.grep("findme");"#, &caps)
            .expect("tools.grep should succeed");
        let parsed_all: serde_json::Value = serde_json::from_str(&grepped_all).unwrap();
        assert_eq!(
            parsed_all,
            serde_json::json!([
                { "path": "a.rs", "line": 2, "text": "    // findme in rust" },
                { "path": "b.md", "line": 1, "text": "# findme in docs" },
                { "path": "notes.txt", "line": 1, "text": "findme in notes" },
            ])
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A scratch repository whose root ignore rules hide `.ejaj/`, holding a
    /// tracked artifact beside untracked artifacts and an ordinary tracked file.
    fn artifact_repo(label: &str, tracked: &str, ignored: &str, untracked: &str) -> PathBuf {
        let dir = scratch_dir(label);
        init_git_repo(&dir);
        fs::write(dir.join(".gitignore"), ".ejaj/\n").unwrap();
        fs::write(dir.join("ordinary.md"), "findme in ordinary\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::write(dir.join(".ejaj/run/tracked.md"), tracked).unwrap();
        fs::write(dir.join(".ejaj/run/ignored.md"), ignored).unwrap();
        fs::write(dir.join(".ejaj/run/untracked.md"), untracked).unwrap();
        run_git(&dir, &["add", ".gitignore", "ordinary.md"]);
        run_git(&dir, &["add", "-f", ".ejaj/run/tracked.md"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);
        dir
    }

    /// Core entry-point behavior: explicit artifact globs reveal tracked,
    /// untracked and root-ignored run artifacts while ordinary files stay
    /// hidden, and discovery leaves the repository byte-for-byte unchanged.
    #[test]
    fn when_listing_files_given_explicit_artifact_glob_then_returns_ignored_and_untracked_artifacts()
     {
        let dir = artifact_repo(
            "artifact-list",
            "findme tracked one\nfindme tracked two\n",
            "findme ignored\n",
            "findme untracked\n",
        );
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir).with_artifact_access(true);

        let before_state = repo_state(&dir);
        let before_tracked = fs::read_to_string(dir.join(".ejaj/run/tracked.md")).unwrap();
        let before_ignored = fs::read_to_string(dir.join(".ejaj/run/ignored.md")).unwrap();
        let before_untracked = fs::read_to_string(dir.join(".ejaj/run/untracked.md")).unwrap();
        let before_ordinary = fs::read_to_string(dir.join("ordinary.md")).unwrap();

        let expected =
            r#"[".ejaj/run/ignored.md",".ejaj/run/tracked.md",".ejaj/run/untracked.md"]"#;
        for glob in [".ejaj/**", ".ejaj", "./.ejaj/**"] {
            let code = format!("return tools.list({glob:?}).sort();");
            let listed = engine
                .run(&code, &caps)
                .unwrap_or_else(|e| panic!("tools.list({glob:?}) should succeed: {e}"));
            assert_eq!(
                listed, expected,
                "tools.list({glob:?}) must reveal every artifact"
            );
            assert!(
                !listed.contains("ordinary.md"),
                "an ordinary file leaked into tools.list({glob:?}): {listed}"
            );
        }

        let narrowed = engine
            .run(r#"return tools.list(".ejaj/**/*.md").sort();"#, &caps)
            .expect("the narrowed artifact glob should succeed");
        assert_eq!(
            narrowed, expected,
            "only `.md` artifacts are listed: {narrowed}"
        );

        assert_eq!(
            repo_state(&dir),
            before_state,
            "listing artifact globs changed the repository status"
        );
        assert_eq!(
            fs::read_to_string(dir.join(".ejaj/run/tracked.md")).unwrap(),
            before_tracked,
            "listing rewrote the tracked artifact"
        );
        assert_eq!(
            fs::read_to_string(dir.join(".ejaj/run/ignored.md")).unwrap(),
            before_ignored,
            "listing rewrote the ignored artifact"
        );
        assert_eq!(
            fs::read_to_string(dir.join(".ejaj/run/untracked.md")).unwrap(),
            before_untracked,
            "listing rewrote the untracked artifact"
        );
        assert_eq!(
            fs::read_to_string(dir.join("ordinary.md")).unwrap(),
            before_ordinary,
            "listing rewrote an ordinary file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Core entry-point behavior: an explicit artifact glob searches tracked,
    /// untracked and root-ignored artifacts in Git order with 1-based line
    /// numbers, keeps the match and line caps, and never returns ordinary
    /// files or errors on no matches.
    #[test]
    fn when_searching_files_given_explicit_artifact_glob_then_returns_ignored_and_untracked_matches()
     {
        let dir = artifact_repo(
            "artifact-grep",
            "first line\nfindme tracked one\nfindme tracked two\n",
            "findme ignored\n",
            "findme untracked\n",
        );
        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir).with_artifact_access(true);

        let found = engine
            .run(r#"return tools.grep("findme", ".ejaj/**");"#, &caps)
            .expect("an explicit artifact glob search should succeed");
        let parsed: serde_json::Value = serde_json::from_str(&found).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "path": ".ejaj/run/ignored.md", "line": 1, "text": "findme ignored" },
                { "path": ".ejaj/run/tracked.md", "line": 2, "text": "findme tracked one" },
                { "path": ".ejaj/run/tracked.md", "line": 3, "text": "findme tracked two" },
                { "path": ".ejaj/run/untracked.md", "line": 1, "text": "findme untracked" },
            ]),
            "every artifact line is returned with its 1-based line number: {found}"
        );
        assert!(
            !found.contains("ordinary.md"),
            "an ordinary file matched the artifact search: {found}"
        );

        let no_matches = engine
            .run(
                r#"return tools.grep("definitely-not-present", ".ejaj/**");"#,
                &caps,
            )
            .expect("a no-match artifact search is an empty array");
        assert_eq!(no_matches, "[]");

        // Maximum-limit fixture: more matching lines than the public cap.
        let limit_dir = scratch_dir("artifact-grep-limit");
        init_git_repo(&limit_dir);
        fs::write(limit_dir.join(".gitignore"), ".ejaj/\n").unwrap();
        fs::create_dir_all(limit_dir.join(".ejaj/run")).unwrap();
        let total = GREP_MATCH_LIMIT + 1;
        let body: String = (1..=total)
            .map(|line| format!("artifact needle {line}\n"))
            .collect();
        fs::write(limit_dir.join(".ejaj/run/many.md"), body).unwrap();
        let limit_caps = Capabilities::read_only(&limit_dir).with_artifact_access(true);
        let limited = engine
            .run(
                r#"
                const matches = tools.grep("artifact needle", ".ejaj/**");
                const last = matches[matches.length - 1];
                return {
                    count: matches.length,
                    firstPath: matches[0].path,
                    firstLine: matches[0].line,
                    firstText: matches[0].text,
                    lastLine: last.line,
                    lastText: last.text,
                    beyondCap: matches.filter((match) => match.line === 1001).length,
                };
                "#,
                &limit_caps,
            )
            .expect("tools.grep over the cap should succeed");
        let limited: serde_json::Value = serde_json::from_str(&limited).unwrap();
        assert_eq!(limited["count"], serde_json::json!(GREP_MATCH_LIMIT));
        assert_eq!(limited["firstPath"], serde_json::json!(".ejaj/run/many.md"));
        assert_eq!(limited["firstLine"], serde_json::json!(1));
        assert_eq!(limited["firstText"], serde_json::json!("artifact needle 1"));
        assert_eq!(limited["lastLine"], serde_json::json!(1_000));
        assert_eq!(
            limited["lastText"],
            serde_json::json!("artifact needle 1000")
        );
        assert_eq!(limited["beyondCap"], serde_json::json!(0));

        // UTF-8 boundary fixture: a matched line over the per-line cap.
        let long_dir = scratch_dir("artifact-grep-line-cap");
        init_git_repo(&long_dir);
        fs::write(long_dir.join(".gitignore"), ".ejaj/\n").unwrap();
        fs::create_dir_all(long_dir.join(".ejaj/run")).unwrap();
        let prefix = format!("needle {}", "b".repeat(1_992));
        let long_line = format!("{prefix}€{}", "c".repeat(100));
        assert_eq!(long_line.len(), 2_102);
        fs::write(long_dir.join(".ejaj/run/long.md"), format!("{long_line}\n")).unwrap();
        let long_caps = Capabilities::read_only(&long_dir).with_artifact_access(true);
        let capped = engine
            .run(
                r#"return tools.grep("needle", ".ejaj/run/long.md");"#,
                &long_caps,
            )
            .expect("a long artifact line search should succeed");
        let capped: serde_json::Value = serde_json::from_str(&capped).unwrap();
        let expected_text = format!("{prefix}... [line truncated to 2000 bytes; +103 bytes]");
        assert_eq!(
            capped,
            serde_json::json!([
                { "path": ".ejaj/run/long.md", "line": 1, "text": expected_text },
            ]),
            "an over-limit artifact line keeps the ordinary truncation marker: {capped}"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&limit_dir);
        let _ = fs::remove_dir_all(&long_dir);
    }

    /// Contract/invariant: the artifact directory's own ignore file never
    /// appears in an artifact listing or search, even though its contents match
    /// the pattern, while every other artifact at every depth is revealed.
    #[test]
    fn when_discovering_files_given_artifact_ignore_file_then_filters_it_from_listing_and_search() {
        let dir = scratch_dir("artifact-ignore-file");
        init_git_repo(&dir);
        fs::write(dir.join(".gitignore"), ".ejaj/\n").unwrap();
        fs::create_dir_all(dir.join(".ejaj/run")).unwrap();
        fs::create_dir_all(dir.join(".ejaj/deep/nested")).unwrap();
        fs::write(
            dir.join(".ejaj/.gitignore"),
            "findme inside the artifact ignore file\n",
        )
        .unwrap();
        fs::write(dir.join(".ejaj/top.md"), "findme top\n").unwrap();
        fs::write(dir.join(".ejaj/run/a.md"), "findme alpha\n").unwrap();
        fs::write(dir.join(".ejaj/deep/nested/b.md"), "findme beta\n").unwrap();
        run_git(&dir, &["add", ".gitignore"]);
        run_git(&dir, &["add", "-f", ".ejaj/run/a.md"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir).with_artifact_access(true);

        let expected_listing = r#"[".ejaj/deep/nested/b.md",".ejaj/run/a.md",".ejaj/top.md"]"#;
        for glob in [".ejaj/**", "./.ejaj/**"] {
            let code = format!("return tools.list({glob:?}).sort();");
            let listed = engine
                .run(&code, &caps)
                .unwrap_or_else(|e| panic!("tools.list({glob:?}) should succeed: {e}"));
            assert_eq!(
                listed, expected_listing,
                "the artifact ignore file leaked into tools.list({glob:?}): {listed}"
            );
            assert!(
                !listed.contains(".gitignore"),
                "the artifact ignore file was listed: {listed}"
            );
        }

        let expected_search = serde_json::json!([
            { "path": ".ejaj/deep/nested/b.md", "line": 1, "text": "findme beta" },
            { "path": ".ejaj/run/a.md", "line": 1, "text": "findme alpha" },
            { "path": ".ejaj/top.md", "line": 1, "text": "findme top" },
        ]);
        for glob in [".ejaj/**", "./.ejaj/**"] {
            let code = format!("return tools.grep(\"findme\", {glob:?});");
            let found = engine
                .run(&code, &caps)
                .unwrap_or_else(|e| panic!("tools.grep({glob:?}) should succeed: {e}"));
            let parsed: serde_json::Value = serde_json::from_str(&found).unwrap();
            assert_eq!(
                parsed, expected_search,
                "the artifact ignore file matched tools.grep({glob:?}): {found}"
            );
            assert!(
                !found.contains(".ejaj/.gitignore"),
                "the artifact ignore file produced a grep record: {found}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Empty/zero boundary: a repository with no `.ejaj/` directory yields an
    /// empty array from both artifact discovery bindings rather than an error.
    #[test]
    fn when_discovering_files_given_missing_artifact_directory_then_returns_empty_results() {
        let dir = scratch_dir("artifact-missing-dir");
        init_git_repo(&dir);
        fs::write(dir.join("ordinary.md"), "findme in ordinary\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir).with_artifact_access(true);

        for glob in [".ejaj/**", ".ejaj", "./.ejaj/**"] {
            let code = format!("return tools.list({glob:?});");
            let listed = engine
                .run(&code, &caps)
                .unwrap_or_else(|e| panic!("tools.list({glob:?}) should succeed: {e}"));
            assert_eq!(
                listed, "[]",
                "an absent artifact directory lists nothing for {glob:?}"
            );
        }

        for glob in [".ejaj/**", "./.ejaj/**"] {
            let code = format!("return tools.grep(\"findme\", {glob:?});");
            let found = engine
                .run(&code, &caps)
                .unwrap_or_else(|e| panic!("tools.grep({glob:?}) should succeed: {e}"));
            assert_eq!(
                found, "[]",
                "an absent artifact directory matches nothing for {glob:?}"
            );
        }

        assert!(
            !dir.join(".ejaj").exists(),
            "discovery created the absent artifact directory"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Malformed/invalid boundary: traversal and absolute artifact globs keep
    /// their established wordings before Git runs or the absent-directory
    /// shortcut applies, and an empty pattern is rejected before glob
    /// validation on the search path.
    #[test]
    fn when_discovering_files_given_invalid_artifact_glob_then_rejects_before_searching() {
        let dir = scratch_dir("artifact-invalid-glob");
        init_git_repo(&dir);
        fs::write(dir.join("ordinary.md"), "findme in ordinary\n").unwrap();
        run_git(&dir, &["add", "-A"]);
        run_git(&dir, &["commit", "-q", "-m", "initial"]);
        assert!(
            !dir.join(".ejaj").exists(),
            "the fixture must not have an artifact directory"
        );

        let engine = QuickJsEngine::new();
        let caps = Capabilities::read_only(&dir).with_artifact_access(true);

        let list_traversal = engine
            .run(r#"return tools.list("../.ejaj/**");"#, &caps)
            .expect_err("a parent-traversal artifact glob must be rejected");
        assert!(
            list_traversal.contains("may not reference parent or root directories"),
            "the listing traversal error keeps its wording: {list_traversal}"
        );

        let grep_traversal = engine
            .run(r#"return tools.grep("findme", "../.ejaj/**");"#, &caps)
            .expect_err("a parent-traversal artifact glob must be rejected");
        assert!(
            grep_traversal.contains("may not reference parent or root directories"),
            "the search traversal error keeps its wording: {grep_traversal}"
        );

        let list_absolute = engine
            .run(r#"return tools.list("/.ejaj/**");"#, &caps)
            .expect_err("an absolute artifact glob must be rejected");
        assert!(
            list_absolute.contains("must be relative to the project root"),
            "the listing absolute error keeps its wording: {list_absolute}"
        );

        let grep_absolute = engine
            .run(r#"return tools.grep("findme", "/.ejaj/**");"#, &caps)
            .expect_err("an absolute artifact glob must be rejected");
        assert!(
            grep_absolute.contains("must be relative to the project root"),
            "the search absolute error keeps its wording: {grep_absolute}"
        );

        let empty_explicit = engine
            .run(r#"return tools.grep("", ".ejaj/**");"#, &caps)
            .expect_err("an empty pattern must stay an error");
        assert!(
            empty_explicit.contains("`pattern` must not be empty"),
            "the empty-pattern error keeps its wording: {empty_explicit}"
        );

        let empty_before_glob = engine
            .run(r#"return tools.grep("", "../.ejaj/**");"#, &caps)
            .expect_err("an empty pattern must stay an error");
        assert!(
            empty_before_glob.contains("`pattern` must not be empty"),
            "the empty-pattern error precedes glob validation: {empty_before_glob}"
        );
        assert!(
            !empty_before_glob.contains("may not reference parent or root directories"),
            "the glob wording must not replace the empty-pattern wording: {empty_before_glob}"
        );

        assert!(
            !dir.join(".ejaj").exists(),
            "rejected discovery created the absent artifact directory"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The trait-boundary fake: mirrors the decisions module's fake runner,
    /// recording every batch it is asked to decide and returning a fixed
    /// result sequence. Interior mutability is test-harness scaffolding, not
    /// production state.
    struct FakeRunner {
        results: Vec<Result<DecisionResponse, String>>,
        calls: Mutex<Vec<(Vec<JsonValue>, Vec<DecisionQuestion>)>>,
        delay: Duration,
    }

    impl FakeRunner {
        fn new(results: Vec<Result<DecisionResponse, String>>) -> FakeRunner {
            FakeRunner {
                results,
                calls: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
            }
        }

        /// The same recording fake, but every batch it handles takes the given
        /// amount of host time before it answers.
        fn sleeping(results: Vec<Result<DecisionResponse, String>>, delay: Duration) -> FakeRunner {
            FakeRunner {
                results,
                calls: Mutex::new(Vec::new()),
                delay,
            }
        }

        fn calls(&self) -> Vec<(Vec<JsonValue>, Vec<DecisionQuestion>)> {
            self.calls
                .lock()
                .expect("the fake runner's call log is never poisoned")
                .clone()
        }
    }

    impl DecisionRunner for FakeRunner {
        fn decide_batch(
            &self,
            states: &[JsonValue],
            questions: &[DecisionQuestion],
        ) -> Vec<Result<DecisionResponse, String>> {
            self.calls
                .lock()
                .expect("the fake runner's call log is never poisoned")
                .push((states.to_vec(), questions.to_vec()));
            std::thread::sleep(self.delay);
            self.results.clone()
        }
    }

    /// One decoded decisions response carrying exactly the given answers.
    fn decision_response(answers: Vec<(&str, DecisionAnswer)>) -> DecisionResponse {
        DecisionResponse {
            answers: answers
                .into_iter()
                .map(|(id, answer)| (id.to_string(), answer))
                .collect(),
            usage: TokenUsage::default(),
        }
    }

    /// The eight state objects used by the conversion tests, in input order.
    const DECIDE_STATES: &str = r#"[
        {"index": 0, "label": "alpha"},
        {"index": 1, "label": "beta"},
        {"index": 2, "label": "gamma"},
        {"index": 3, "label": "delta"},
        {"index": 4, "label": "epsilon"},
        {"index": 5, "label": "zeta"},
        {"index": 6, "label": "eta"},
        {"index": 7, "label": "theta"}
    ]"#;

    /// One question of each kind, in the JavaScript object's key order.
    const THREE_QUESTIONS: &str = r#"{
        "is_helpful": {"type": "bool", "instructions": "Judge the state carefully.", "true_criteria": "the state is helpful", "false_criteria": "the state is not helpful"},
        "next_step": {"type": "choice", "instructions": "Pick the next step.", "choices": {"first": "do the first thing", "second": "do the second thing"}},
        "quality": {"type": "score", "instructions": "Rate the quality.", "criteria": ["poor", "fair", "excellent"]}
    }"#;

    /// Contract and invariant check: the runner sees the state slice exactly as
    /// the caller supplied it and the questions as typed values in JavaScript
    /// key order, with choice pairs and score criteria in their source order.
    #[test]
    fn when_decide_called_given_three_question_kinds_then_runner_receives_ordered_typed_questions_and_exact_state_slices()
     {
        let dir = scratch_dir("decide-ordered-inputs");
        let engine = QuickJsEngine::new();
        let fake = Arc::new(FakeRunner::new(Vec::new()));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));

        let code = format!("return tools.decide({DECIDE_STATES}, {THREE_QUESTIONS});");
        engine
            .run(&code, &caps)
            .expect("a valid batch of three question kinds must run");

        let calls = fake.calls();
        assert_eq!(
            calls.len(),
            1,
            "the batch must reach the runner exactly once"
        );
        let (states, questions) = &calls[0];

        let expected_states = vec![
            serde_json::json!({"index": 0, "label": "alpha"}),
            serde_json::json!({"index": 1, "label": "beta"}),
            serde_json::json!({"index": 2, "label": "gamma"}),
            serde_json::json!({"index": 3, "label": "delta"}),
            serde_json::json!({"index": 4, "label": "epsilon"}),
            serde_json::json!({"index": 5, "label": "zeta"}),
            serde_json::json!({"index": 6, "label": "eta"}),
            serde_json::json!({"index": 7, "label": "theta"}),
        ];
        assert_eq!(
            states, &expected_states,
            "states must keep their input order"
        );

        let expected_questions = vec![
            DecisionQuestion::Bool {
                name: "is_helpful".to_string(),
                instructions: "Judge the state carefully.".to_string(),
                true_criteria: "the state is helpful".to_string(),
                false_criteria: "the state is not helpful".to_string(),
            },
            DecisionQuestion::Choice {
                name: "next_step".to_string(),
                instructions: "Pick the next step.".to_string(),
                choices: vec![
                    ("first".to_string(), "do the first thing".to_string()),
                    ("second".to_string(), "do the second thing".to_string()),
                ],
            },
            DecisionQuestion::Score {
                name: "quality".to_string(),
                instructions: "Rate the quality.".to_string(),
                criteria: vec![
                    "poor".to_string(),
                    "fair".to_string(),
                    "excellent".to_string(),
                ],
            },
        ];
        assert_eq!(
            questions, &expected_questions,
            "questions must be typed and keep JavaScript key order"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Core entry-point behavior: every successful entry is self-describing and
    /// carries the runner's exact bool, choice and score answer values under the
    /// question ids.
    #[test]
    fn when_decide_returns_given_runner_answers_then_each_entry_carries_exact_typed_answer_values()
    {
        let dir = scratch_dir("decide-answer-conversion");
        let engine = QuickJsEngine::new();
        let response = decision_response(vec![
            ("is_helpful", DecisionAnswer::Bool { probability: 0.875 }),
            (
                "next_step",
                DecisionAnswer::Choice {
                    choice: "second".to_string(),
                    confidence: 0.75,
                    probabilities: BTreeMap::from([
                        ("first".to_string(), 0.125),
                        ("second".to_string(), 0.875),
                    ]),
                },
            ),
            (
                "quality",
                DecisionAnswer::Score {
                    score: 7.5,
                    confidence: 0.625,
                },
            ),
        ]);
        let fake = Arc::new(FakeRunner::new(vec![Ok(response); 8]));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));

        let code = format!("return tools.decide({DECIDE_STATES}, {THREE_QUESTIONS});");
        let output = engine
            .run(&code, &caps)
            .expect("a successful batch must return its result array");
        let parsed: JsonValue = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("the result must be JSON, got {output}: {error}"));

        let expected_entry = serde_json::json!({
            "ok": true,
            "answers": {
                "is_helpful": {"type": "bool", "probability": 0.875},
                "next_step": {
                    "type": "choice",
                    "choice": "second",
                    "confidence": 0.75,
                    "probabilities": {"first": 0.125, "second": 0.875}
                },
                "quality": {"type": "score", "score": 7.5, "confidence": 0.625}
            }
        });
        let expected = JsonValue::Array(vec![expected_entry; 8]);
        assert_eq!(
            parsed, expected,
            "each entry must carry ok:true and the exact typed answers"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Edge-case table: a mixed runner result keeps index alignment, with each
    /// Ok entry in the success shape and each Err entry carrying the runner's
    /// exact error text unchanged.
    #[test]
    fn when_decide_returns_given_mixed_results_then_entries_are_index_aligned_with_ok_and_error_shapes()
     {
        let dir = scratch_dir("decide-mixed-results");
        let engine = QuickJsEngine::new();
        let results = (0..8)
            .map(|index| match index {
                1 => Err("runner error: item 1 failed".to_string()),
                4 => Err("runner error: item 4 failed".to_string()),
                _ => Ok(decision_response(vec![(
                    "is_helpful",
                    DecisionAnswer::Bool { probability: 0.5 },
                )])),
            })
            .collect();
        let fake = Arc::new(FakeRunner::new(results));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));

        let code = format!("return tools.decide({DECIDE_STATES}, {THREE_QUESTIONS});");
        let output = engine
            .run(&code, &caps)
            .expect("a mixed batch must still return a full result array");
        let parsed: JsonValue = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("the result must be JSON, got {output}: {error}"));
        let entries = parsed
            .as_array()
            .unwrap_or_else(|| panic!("the result must be an array, got {output}"));
        assert_eq!(entries.len(), 8, "the result must stay the input length");

        let success = serde_json::json!({
            "ok": true,
            "answers": {"is_helpful": {"type": "bool", "probability": 0.5}}
        });
        for index in [0usize, 2, 3, 5, 6, 7] {
            assert_eq!(entries[index], success, "index {index} must be a success");
        }
        assert_eq!(
            entries[1],
            serde_json::json!({"ok": false, "error": "runner error: item 1 failed"}),
            "index 1 must carry the runner's exact error"
        );
        assert_eq!(
            entries[4],
            serde_json::json!({"ok": false, "error": "runner error: item 4 failed"}),
            "index 4 must carry the runner's exact error"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Edge-case table: a short runner result fills the missing tail with
    /// per-item failures at exactly the input length, and a long result is
    /// truncated to the input length.
    #[test]
    fn when_decide_returns_given_runner_result_count_mismatch_then_missing_indices_fail_and_extra_results_are_ignored()
     {
        let dir = scratch_dir("decide-result-count-mismatch");
        let engine = QuickJsEngine::new();
        let code = format!("return tools.decide({DECIDE_STATES}, {THREE_QUESTIONS});");
        let success = serde_json::json!({
            "ok": true,
            "answers": {"is_helpful": {"type": "bool", "probability": 0.5}}
        });

        let short = (0..5)
            .map(|_| {
                Ok(decision_response(vec![(
                    "is_helpful",
                    DecisionAnswer::Bool { probability: 0.5 },
                )]))
            })
            .collect();
        let short_caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(Arc::new(FakeRunner::new(short)))));
        let output = engine
            .run(&code, &short_caps)
            .expect("a short runner result must not panic");
        let parsed: JsonValue = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("the result must be JSON, got {output}: {error}"));
        let entries = parsed
            .as_array()
            .unwrap_or_else(|| panic!("the result must be an array, got {output}"));
        assert_eq!(
            entries.len(),
            8,
            "a short result must not shorten the array"
        );
        for (index, entry) in entries.iter().take(5).enumerate() {
            assert_eq!(entry, &success, "index {index} must be a success");
        }
        for (index, message) in [
            (
                5usize,
                "tools.decide: decision runner returned no result for state at index 5",
            ),
            (
                6,
                "tools.decide: decision runner returned no result for state at index 6",
            ),
            (
                7,
                "tools.decide: decision runner returned no result for state at index 7",
            ),
        ] {
            assert_eq!(
                entries[index],
                serde_json::json!({"ok": false, "error": message}),
                "index {index} must be a locally generated failure"
            );
        }

        let long = (0..10)
            .map(|index| {
                Ok(decision_response(vec![(
                    "is_helpful",
                    DecisionAnswer::Bool {
                        probability: f64::from(index) + 1.5,
                    },
                )]))
            })
            .collect();
        let long_caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(Arc::new(FakeRunner::new(long)))));
        let output = engine
            .run(&code, &long_caps)
            .expect("an extra-long runner result must not panic");
        let parsed: JsonValue = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("the result must be JSON, got {output}: {error}"));
        let expected: Vec<JsonValue> = (0..8)
            .map(|index| {
                serde_json::json!({
                    "ok": true,
                    "answers": {
                        "is_helpful": {
                            "type": "bool",
                            "probability": f64::from(index) + 1.5
                        }
                    }
                })
            })
            .collect();
        assert_eq!(
            parsed,
            JsonValue::Array(expected),
            "results beyond the input length must be ignored"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Core entry-point behavior: every existing constructor keeps exactly the
    /// tool keys it exposed before decision support existed, with no `decide`
    /// key anywhere.
    #[test]
    fn when_tool_keys_enumerated_given_existing_constructors_then_no_decide_key_and_phase_arrays_unchanged()
     {
        let dir = scratch_dir("existing-constructor-keys");
        let engine = QuickJsEngine::new();
        let read_only_keys = r#"["diff","grep","list","read"]"#;
        let code_keys = r#"["diff","grep","list","read","replace","write"]"#;

        let phases = [
            (Phase::Plan, read_only_keys),
            (Phase::Spec, read_only_keys),
            (Phase::Tickets, read_only_keys),
            (Phase::Triage, read_only_keys),
            (Phase::Code, code_keys),
            (Phase::Review, read_only_keys),
            (Phase::Summary, read_only_keys),
            (Phase::Diagnose, read_only_keys),
        ];
        for (phase, expected) in phases {
            let caps = Capabilities::for_phase(phase).with_root(&dir);
            let keys = engine
                .run("return Object.keys(tools).sort();", &caps)
                .expect("keys query should succeed");
            assert_eq!(keys, expected, "phase {phase:?}");
            assert!(!keys.contains("decide"), "phase {phase:?} exposed decide");
        }

        let read_only_keys_seen = engine
            .run(
                "return Object.keys(tools).sort();",
                &Capabilities::read_only(&dir),
            )
            .expect("keys query should succeed");
        assert_eq!(read_only_keys_seen, read_only_keys);
        assert!(!read_only_keys_seen.contains("decide"));

        let read_write_keys_seen = engine
            .run(
                "return Object.keys(tools).sort();",
                &Capabilities::read_write(&dir),
            )
            .expect("keys query should succeed");
        assert_eq!(read_write_keys_seen, code_keys);
        assert!(!read_write_keys_seen.contains("decide"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Unauthorized/forbidden boundary: without a decision handle the binding
    /// does not exist at all, so the call fails as an ordinary non-function
    /// call and the runner behind the seam is never reached.
    #[test]
    fn when_decide_called_given_no_handle_present_then_not_a_function_and_zero_runner_calls() {
        let dir = scratch_dir("decide-absent");
        let engine = QuickJsEngine::new();
        let fake = Arc::new(FakeRunner::new(Vec::new()));

        let shapes = [
            Capabilities::read_only(&dir),
            Capabilities::read_write(&dir),
            Capabilities::for_phase(Phase::Code).with_root(&dir),
            Capabilities::for_phase(Phase::Diagnose).with_root(&dir),
        ];
        for caps in shapes {
            let error = engine
                .run(
                    r#"return tools.decide([{"index": 0}], [{"name": "is_helpful"}]);"#,
                    &caps,
                )
                .expect_err("decide must not be a function without a handle");
            assert!(
                error.contains("not a function"),
                "unexpected error shape: {error}"
            );
            assert!(
                fake.calls().is_empty(),
                "the runner must not be called without a handle"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Core entry-point behavior: a decision handle makes `decide` visible
    /// next to the phase's existing bindings, and clearing the handle removes
    /// the key again without disturbing the rest.
    #[test]
    fn when_decide_visibility_checked_given_handle_set_then_decide_present_and_clearing_it_removes_the_key()
     {
        let dir = scratch_dir("decide-visibility");
        let engine = QuickJsEngine::new();
        let fake = Arc::new(FakeRunner::new(Vec::new()));
        let handle = DecisionHandle::new(fake);

        let read_only_caps =
            Capabilities::read_only(&dir).with_decision_handle(Some(handle.clone()));
        let with_decide = engine
            .run("return Object.keys(tools).sort();", &read_only_caps)
            .expect("keys query should succeed");
        assert_eq!(with_decide, r#"["decide","diff","grep","list","read"]"#);

        let cleared = read_only_caps.clone().with_decision_handle(None);
        assert_eq!(
            cleared.decision_handle, None,
            "clearing the handle must leave no handle behind"
        );
        let without_decide = engine
            .run("return Object.keys(tools).sort();", &cleared)
            .expect("keys query should succeed");
        assert_eq!(without_decide, r#"["diff","grep","list","read"]"#);

        let code_caps = Capabilities::for_phase(Phase::Code)
            .with_root(&dir)
            .with_decision_handle(Some(handle));
        let code_keys = engine
            .run("return Object.keys(tools).sort();", &code_caps)
            .expect("keys query should succeed");
        assert_eq!(
            code_keys,
            r#"["decide","diff","grep","list","read","replace","write"]"#
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Contract and invariant check: re-rooting and artifact scoping leave the
    /// handle attached, and capability equality follows the runner identity the
    /// handle wraps.
    #[test]
    fn when_capabilities_rerooted_given_handle_present_then_decide_preserved_and_equality_follows_runner_identity()
     {
        let root = scratch_dir("decide-reroot");
        let re_rooted = root.join("re-rooted");
        let engine = QuickJsEngine::new();
        let runner: Arc<dyn DecisionRunner> = Arc::new(FakeRunner::new(Vec::new()));
        let same_runner_handle = DecisionHandle::new(Arc::clone(&runner));
        let different_runner_handle = DecisionHandle::new(Arc::new(FakeRunner::new(Vec::new())));

        let base =
            Capabilities::read_only(&root).with_decision_handle(Some(same_runner_handle.clone()));

        let rerooted = base.clone().with_root(&re_rooted);
        let rerooted_keys = engine
            .run("return Object.keys(tools).sort();", &rerooted)
            .expect("keys query should succeed after re-rooting");
        assert_eq!(rerooted_keys, r#"["decide","diff","grep","list","read"]"#);

        let artifact_scoped = rerooted.clone().with_artifact_access(true);
        let artifact_keys = engine
            .run("return Object.keys(tools).sort();", &artifact_scoped)
            .expect("keys query should succeed with artifact access");
        assert_eq!(artifact_keys, r#"["decide","diff","grep","list","read"]"#);

        assert_eq!(
            artifact_scoped,
            Capabilities::read_only(&re_rooted)
                .with_artifact_access(true)
                .with_decision_handle(Some(same_runner_handle.clone())),
            "capabilities built with the same runner must compare equal"
        );
        assert_ne!(
            artifact_scoped,
            Capabilities::read_only(&re_rooted)
                .with_artifact_access(true)
                .with_decision_handle(Some(different_runner_handle)),
            "capabilities built with different runners must compare unequal"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: batch cardinality is confined to the decisions
    /// module's inclusive 8..=64 bound, and every rejected batch makes zero
    /// runner calls.
    #[test]
    fn when_decide_called_given_batch_below_minimum_or_above_maximum_then_throws_and_makes_no_decision_call()
     {
        let dir = scratch_dir("decide-batch-bounds");
        let engine = QuickJsEngine::new();
        let fake = Arc::new(FakeRunner::new(Vec::new()));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));
        const QUESTIONS: &str = r#"{"is_helpful":{"type":"bool","instructions":"Judge the state.","true_criteria":"helpful","false_criteria":"not helpful"}}"#;

        for (count, fragment) in [
            (0usize, "at least 8"),
            (7, "at least 8"),
            (65, "at most 64"),
        ] {
            let code = format!(
                "const states = Array.from({{ length: {count} }}, (_, i) => ({{ index: i }}));\nreturn tools.decide(states, {QUESTIONS});"
            );
            let error = engine
                .run(&code, &caps)
                .expect_err("a batch outside 8..=64 must be rejected");
            assert!(error.contains("tools.decide:"), "count {count}: {error}");
            assert!(error.contains(fragment), "count {count}: {error}");
            assert!(
                error.contains(&format!("(got {count})")),
                "count {count}: {error}"
            );
            assert!(
                fake.calls().is_empty(),
                "count {count} reached the decision runner"
            );
        }

        for count in [8usize, 64] {
            let code = format!(
                "const states = Array.from({{ length: {count} }}, (_, i) => ({{ index: i }}));\ntools.decide(states, {QUESTIONS});\nreturn states.length;"
            );
            let output = engine
                .run(&code, &caps)
                .expect("a batch inside 8..=64 must be accepted");
            assert_eq!(output, count.to_string(), "accepted batch of {count}");
        }

        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "each accepted batch makes exactly one call");
        assert_eq!(calls[0].0.len(), 8);
        assert_eq!(calls[0].0[0], serde_json::json!({ "index": 0 }));
        assert_eq!(calls[0].0[7], serde_json::json!({ "index": 7 }));
        assert_eq!(calls[1].0.len(), 64);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Edge-case table: the per-item size bound is inclusive at exactly 32 KiB
    /// of serialized UTF-8 and rejects a single byte more before any runner
    /// call.
    #[test]
    fn when_decide_called_given_state_item_at_size_boundary_then_exact_limit_passes_and_one_byte_over_fails_without_decision_call()
     {
        let dir = scratch_dir("decide-size-boundary");
        let engine = QuickJsEngine::new();
        // JSON.stringify adds the ten bytes of '{"pad":"' and '"}' around the
        // padding, so these padding lengths serialize to 32768 and 32769.
        let at_limit_padding = 32_758usize;
        let over_limit_padding = 32_759usize;
        const QUESTIONS: &str = r#"{"is_helpful":{"type":"bool","instructions":"Judge the state.","true_criteria":"helpful","false_criteria":"not helpful"}}"#;

        let accepted = Arc::new(FakeRunner::new(Vec::new()));
        let accepted_caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(accepted.clone())));
        let code = format!(
            "const pad = \"x\".repeat({at_limit_padding});\nconst states = Array.from({{ length: 8 }}, () => ({{ pad }}));\ntools.decide(states, {QUESTIONS});\nreturn \"accepted\";"
        );
        let output = engine
            .run(&code, &accepted_caps)
            .expect("an item at exactly the size limit must be accepted");
        assert_eq!(output, "accepted");
        let calls = accepted.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.len(), 8);
        assert_eq!(
            serde_json::to_string(&calls[0].0[0])
                .expect("a parsed state serializes")
                .len(),
            32_768
        );

        let rejected = Arc::new(FakeRunner::new(Vec::new()));
        let rejected_caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(rejected.clone())));
        let code = format!(
            "const pad = \"x\".repeat({over_limit_padding});\nconst states = Array.from({{ length: 8 }}, () => ({{ pad }}));\nreturn tools.decide(states, {QUESTIONS});"
        );
        let error = engine
            .run(&code, &rejected_caps)
            .expect_err("an item one byte over the size limit must be rejected");
        assert!(
            error.contains("state at index 0 is 32769 bytes serialized"),
            "{error}"
        );
        assert!(error.contains("32768-byte per-state limit"), "{error}");
        assert!(
            rejected.calls().is_empty(),
            "the oversized batch reached the decision runner"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Edge-case table: every state item that is not a JSON-serializable
    /// object kind is rejected at the binder, before any runner call.
    #[test]
    fn when_decide_called_given_non_object_state_item_then_throws_validation_error_and_makes_no_decision_call()
     {
        let dir = scratch_dir("decide-non-object-states");
        let engine = QuickJsEngine::new();
        let fake = Arc::new(FakeRunner::new(Vec::new()));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));
        const QUESTIONS: &str = r#"{"is_helpful":{"type":"bool","instructions":"Judge the state.","true_criteria":"helpful","false_criteria":"not helpful"}}"#;

        let items = [
            ("null", "null"),
            ("array", "[1, 2, 3]"),
            ("number", "42"),
            ("string", "\"state\""),
            ("boolean", "true"),
            ("undefined", "undefined"),
            ("function", "(function () {})"),
            ("bigint", "10n"),
            (
                "self reference",
                "(() => { const cyclic = {}; cyclic.self = cyclic; return cyclic; })()",
            ),
        ];
        for (label, expression) in items {
            let code = format!(
                "const bad = {expression};\nconst states = [bad];\nfor (let i = 0; i < 7; i += 1) {{ states.push({{ index: i }}); }}\nreturn tools.decide(states, {QUESTIONS});"
            );
            let error = engine
                .run(&code, &caps)
                .expect_err("a non-object state must be rejected");
            assert!(
                error.contains("state at index 0 must be a JSON-serializable object"),
                "{label}: {error}"
            );
            assert!(
                fake.calls().is_empty(),
                "the {label} state reached the decision runner"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Edge-case table: the questions argument must be a non-empty object and
    /// every definition must name a known kind and carry its required fields,
    /// all rejected before any runner call.
    #[test]
    fn when_decide_called_given_invalid_questions_argument_then_throws_and_makes_no_decision_call()
    {
        let dir = scratch_dir("decide-invalid-questions");
        let engine = QuickJsEngine::new();
        let fake = Arc::new(FakeRunner::new(Vec::new()));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));

        let shape = "tools.decide: questions must be a non-empty object mapping question ids to question definitions";
        let definition = "tools.decide: question \"bad\" must have type \"bool\", \"choice\", or \"score\" with its required fields";
        let cases = [
            ("null questions", "null", shape),
            ("array questions", "[]", shape),
            ("empty questions", "{}", shape),
            ("primitive questions", "42", shape),
            (
                "unknown type",
                r#"{"bad":{"type":"unknown","instructions":"x"}}"#,
                definition,
            ),
            (
                "bool without instructions",
                r#"{"bad":{"type":"bool","true_criteria":"y","false_criteria":"n"}}"#,
                definition,
            ),
            (
                "bool missing true criteria",
                r#"{"bad":{"type":"bool","instructions":"x","false_criteria":"n"}}"#,
                definition,
            ),
            (
                "bool mistyped false criteria",
                r#"{"bad":{"type":"bool","instructions":"x","true_criteria":"y","false_criteria":3}}"#,
                definition,
            ),
            (
                "bool empty true criteria",
                r#"{"bad":{"type":"bool","instructions":"x","true_criteria":"","false_criteria":"n"}}"#,
                definition,
            ),
            (
                "choice missing choices",
                r#"{"bad":{"type":"choice","instructions":"x"}}"#,
                definition,
            ),
            (
                "choice mistyped choices",
                r#"{"bad":{"type":"choice","instructions":"x","choices":[]}}"#,
                definition,
            ),
            (
                "choice empty choices",
                r#"{"bad":{"type":"choice","instructions":"x","choices":{}}}"#,
                definition,
            ),
            (
                "choice non-string description",
                r#"{"bad":{"type":"choice","instructions":"x","choices":{"yes":1}}}"#,
                definition,
            ),
            (
                "choice empty description",
                r#"{"bad":{"type":"choice","instructions":"x","choices":{"yes":""}}}"#,
                definition,
            ),
            (
                "score missing criteria",
                r#"{"bad":{"type":"score","instructions":"x"}}"#,
                definition,
            ),
            (
                "score mistyped criteria",
                r#"{"bad":{"type":"score","instructions":"x","criteria":"high"}}"#,
                definition,
            ),
            (
                "score empty criteria",
                r#"{"bad":{"type":"score","instructions":"x","criteria":[]}}"#,
                definition,
            ),
            (
                "score non-string criterion",
                r#"{"bad":{"type":"score","instructions":"x","criteria":["low",2]}}"#,
                definition,
            ),
            (
                "score empty criterion",
                r#"{"bad":{"type":"score","instructions":"x","criteria":[""]}}"#,
                definition,
            ),
        ];
        for (label, questions, expected) in cases {
            let code = format!(
                "const states = Array.from({{ length: 8 }}, (_, i) => ({{ index: i }}));\nreturn tools.decide(states, {questions});"
            );
            let error = engine
                .run(&code, &caps)
                .expect_err("invalid questions must be rejected");
            assert!(error.contains(expected), "{label}: {error}");
            assert!(
                fake.calls().is_empty(),
                "the {label} case reached the decision runner"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// Edge-case table: the per-run call budget is four, counted from the
    /// first invocation, rejects the fifth before parsing, and resets on the
    /// next run.
    #[test]
    fn when_decide_called_given_fifth_call_in_one_run_then_throws_limit_error_and_records_exactly_four_calls()
     {
        let dir = scratch_dir("decide-call-limit");
        let engine = QuickJsEngine::new();
        let fake = Arc::new(FakeRunner::new(Vec::new()));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));
        const QUESTIONS: &str = r#"{"is_helpful":{"type":"bool","instructions":"Judge the state.","true_criteria":"helpful","false_criteria":"not helpful"}}"#;
        let setup = "const states = Array.from({ length: 8 }, (_, i) => ({ index: i }));\n";

        let code = format!(
            "{setup}for (let i = 0; i < 4; i += 1) {{ tools.decide(states, {QUESTIONS}); }}\ntry {{ tools.decide(states, {QUESTIONS}); return \"the fifth call was accepted\"; }} catch (error) {{ return String(error); }}"
        );
        let output = engine
            .run(&code, &caps)
            .expect("the first four calls in one run must succeed");
        assert!(
            output.contains("at most 4 decide calls are allowed in a single script run"),
            "{output}"
        );
        assert_eq!(
            fake.calls().len(),
            4,
            "the rejected fifth call must not reach the runner"
        );

        let code = format!(
            "{setup}for (let i = 0; i < 4; i += 1) {{ tools.decide(states, {QUESTIONS}); }}\nreturn \"four calls\";"
        );
        let output = engine
            .run(&code, &caps)
            .expect("the next run must start with a fresh counter");
        assert_eq!(output, "four calls");
        assert_eq!(fake.calls().len(), 8);

        let code = format!(
            "{setup}for (let i = 0; i < 5; i += 1) {{ tools.decide(states, {QUESTIONS}); }}\nreturn \"five calls\";"
        );
        let error = engine
            .run(&code, &caps)
            .expect_err("the fifth call of a later run must be rejected");
        assert!(error.contains("at most 4 decide calls"), "{error}");
        assert_eq!(fake.calls().len(), 12);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Core entry-point behavior: the decision runner's host time is charged
    /// back to the run, so a runner that sleeps longer than the engine's
    /// deadline still returns its structured answers.
    #[test]
    fn when_decide_call_sleeps_beyond_deadline_given_handle_present_then_structured_answers_return_instead_of_deadline_error()
     {
        let dir = scratch_dir("decide-host-io-offset");
        let engine = QuickJsEngine::new().with_deadline(Duration::from_millis(100));
        let response = decision_response(vec![(
            "is_helpful",
            DecisionAnswer::Bool { probability: 0.5 },
        )]);
        let fake = Arc::new(FakeRunner::sleeping(
            vec![Ok(response); 8],
            Duration::from_millis(300),
        ));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));

        // A short JavaScript burst after the decision stays well inside the
        // base deadline, so only the runner's host time can push the run past
        // the wall clock.
        let code = format!(
            "const answers = tools.decide({DECIDE_STATES}, {THREE_QUESTIONS});\n\
             const until = Date.now() + 50;\n\
             while (Date.now() < until) {{}}\n\
             return answers;"
        );
        let output = engine
            .run(&code, &caps)
            .expect("a decision runner slower than the deadline must still return its answers");

        let parsed: JsonValue = serde_json::from_str(&output)
            .unwrap_or_else(|error| panic!("the result must be JSON, got {output}: {error}"));
        let expected_entry = serde_json::json!({
            "ok": true,
            "answers": {"is_helpful": {"type": "bool", "probability": 0.5}}
        });
        assert_eq!(
            parsed,
            JsonValue::Array(vec![expected_entry; 8]),
            "the sleeping runner's answers must come back in the structured shape"
        );
        assert_eq!(
            fake.calls().len(),
            1,
            "the batch must reach the runner exactly once"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression: a handle alone must not loosen the wall-clock deadline; a
    /// pure JavaScript loop that never asks for a decision is still interrupted
    /// at the configured deadline.
    #[test]
    fn when_pure_javascript_loop_given_handle_present_then_wall_clock_deadline_error_still_occurs()
    {
        let dir = scratch_dir("decide-host-io-pure-loop");
        let engine = QuickJsEngine::new().with_deadline(Duration::from_millis(100));
        let fake = Arc::new(FakeRunner::new(Vec::new()));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));

        let started = Instant::now();
        let error = engine
            .run("while (true) {}", &caps)
            .expect_err("a pure loop must still be interrupted at the deadline");
        let elapsed = started.elapsed();

        assert!(
            error.contains("script exceeded the 100ms wall-clock deadline"),
            "the existing deadline error must be preserved: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the loop must be interrupted at the configured deadline, not the default one: {elapsed:?}"
        );
        assert!(
            fake.calls().is_empty(),
            "a pure loop must not reach the decision runner"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Contract and invariant check: the host-I/O offset belongs to one run,
    /// so a decide call in one run never extends the next run's deadline.
    #[test]
    fn when_script_run_followed_by_another_run_given_prior_decide_call_then_host_offset_does_not_leak_between_runs()
     {
        let dir = scratch_dir("decide-host-io-no-leak");
        let engine = QuickJsEngine::new().with_deadline(Duration::from_millis(100));
        let response = decision_response(vec![(
            "is_helpful",
            DecisionAnswer::Bool { probability: 0.5 },
        )]);
        let fake = Arc::new(FakeRunner::sleeping(
            vec![Ok(response); 8],
            Duration::from_millis(500),
        ));
        let caps = Capabilities::read_only(&dir)
            .with_decision_handle(Some(DecisionHandle::new(fake.clone())));

        let code = format!("return tools.decide({DECIDE_STATES}, {THREE_QUESTIONS});");
        engine
            .run(&code, &caps)
            .expect("the run that made a sleeping decide call must complete");

        let started = Instant::now();
        let error = engine
            .run("while (true) {}", &caps)
            .expect_err("the next run must keep the original deadline");
        let elapsed = started.elapsed();
        assert!(
            error.contains("script exceeded the 100ms wall-clock deadline"),
            "the prior run's host time must not extend this run: {error}"
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "a leaked 500ms offset would postpone this run's 100ms deadline: {elapsed:?}"
        );
        assert_eq!(
            fake.calls().len(),
            1,
            "the pure loop must not call the decision runner"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
