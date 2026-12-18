//! The stable, versioned run-metrics contract and its directly testable
//! filesystem helpers.
//!
//! One run produces one RunMetrics document. It carries the phase and queue
//! measurements the pipeline already owns, the per-role provider usage rolled up
//! from the persisted trajectories, and the summary-rejection categories in
//! their wire vocabulary. The queue and timing structs are carried through from
//! their original modules rather than duplicated here, so a measurement has one
//! representation.
//!
//! The helpers in this module are deliberately small and caller-facing: a
//! duration is floored to whole milliseconds, trajectories are aggregated
//! deterministically in lexical filename order, pricing comes only from the
//! role that served the request, and persistence writes pretty JSON at the top
//! of a session directory only when an exact .ejaj path component is present.

use crate::api::TokenUsage;
use crate::config::Config;
use crate::llm::decisions::{
    DecisionAnswer, DecisionQuestion, DecisionResponse, MAX_DECIDE_BATCH_ITEMS,
    MIN_DECIDE_BATCH_ITEMS,
};
use crate::loops::plan::DOWNSTREAM_RETRY_MARKER;
use crate::orchestrator::{AttemptOutcomeTag, QueueRoundMetrics, TicketStatusTag};
use crate::tools::Phase;

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The version of the serialized metrics contract this crate writes.
pub const METRICS_SCHEMA_VERSION: u32 = 2;

/// The file name a persisted run-metrics document always has.
pub const METRICS_FILE_NAME: &str = "metrics.json";

/// The exact suffix every persisted trajectory file carries.
const TRAJECTORY_SUFFIX: &str = ".traj.json";

/// The closed set of phases, in routing order, used to resolve a role's
/// configured rates through the configuration's canonical routing.
const ROUTE_PHASES: [Phase; 7] = [
    Phase::Plan,
    Phase::Spec,
    Phase::Tickets,
    Phase::Triage,
    Phase::Code,
    Phase::Review,
    Phase::Summary,
];

/// The run-level terminal outcome, in the stable wire vocabulary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcome {
    /// Every post-handoff phase handed off and the run finished.
    #[default]
    Complete,
    /// A reached phase returned a recoverable retry.
    Retry,
    /// A handoff artifact could not be written.
    WriteFailed,
    /// The summary pass produced no usable summary.
    SummaryFailed,
    /// A Git operation failed.
    GitFailed,
}

/// The final outcome of one unattended pass, in the stable wire vocabulary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassOutcome {
    /// The pass produced its handoff.
    Handoff,
    /// The pass ended its own turn without a handoff.
    #[default]
    TurnEnd,
    /// The pass failed on an API error.
    FailedApi,
    /// The pass failed on a transport error.
    FailedTransport,
    /// The pass failed on a malformed response.
    FailedMalformed,
    /// The pass reached its step limit.
    FailedStepLimit,
    /// The pass reached its context guard.
    FailedContextGuard,
}

impl PassOutcome {
    /// Map one agent-loop failure kind into the stable wire pass outcome.
    pub(crate) fn from_failure_kind(kind: crate::loops::FailureKind) -> Self {
        match kind {
            crate::loops::FailureKind::Api => Self::FailedApi,
            crate::loops::FailureKind::Transport => Self::FailedTransport,
            crate::loops::FailureKind::Malformed => Self::FailedMalformed,
            crate::loops::FailureKind::StepLimit => Self::FailedStepLimit,
            crate::loops::FailureKind::ContextGuard => Self::FailedContextGuard,
        }
    }
}

/// The final outcome of the summary pass, in the stable wire vocabulary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryOutcome {
    /// A candidate was accepted as the canonical summary.
    Accepted,
    /// No present candidate satisfied the format before the cap.
    #[default]
    Invalid,
    /// The pass failed on an API error.
    FailedApi,
    /// The pass failed on a transport error.
    FailedTransport,
    /// The pass failed on a malformed response.
    FailedMalformed,
    /// The pass reached its step limit.
    FailedStepLimit,
    /// The pass reached its context guard.
    FailedContextGuard,
}

impl SummaryOutcome {
    /// Map one agent-loop failure kind into the stable wire summary outcome.
    pub(crate) fn from_failure_kind(kind: crate::loops::FailureKind) -> Self {
        match kind {
            crate::loops::FailureKind::Api => Self::FailedApi,
            crate::loops::FailureKind::Transport => Self::FailedTransport,
            crate::loops::FailureKind::Malformed => Self::FailedMalformed,
            crate::loops::FailureKind::StepLimit => Self::FailedStepLimit,
            crate::loops::FailureKind::ContextGuard => Self::FailedContextGuard,
        }
    }
}

/// How a run handled a dirty working tree before the agents started, in the
/// stable wire vocabulary. A clean-start run omits the field entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DirtyHandling {
    /// The run continued over the pre-existing changes.
    Continued,
    /// The preflight stash was popped back after the run.
    StashedRestored,
    /// The preflight stash was left in the stash list.
    StashedLeft,
}

/// One run's complete, versioned metrics document.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RunMetrics {
    /// The contract version this document was written with.
    pub schema_version: u32,
    /// The canonical configured mode that routed the run.
    pub mode: String,
    /// The configured model name of every active provider role, keyed by the
    /// canonical role label. Inactive roles are absent.
    pub provider_models: BTreeMap<String, String>,
    /// The run-level terminal outcome.
    pub terminal_outcome: TerminalOutcome,
    /// The phase or artifact that explains a non-complete terminal outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_detail: Option<String>,
    /// The whole measured run, in whole milliseconds.
    pub elapsed_ms: u64,
    /// The plan interview's sent turns and measured ask intervals.
    pub plan_interview: PlanInterviewMetrics,
    /// Run-level HTTP requests, summed over every role.
    pub http_requests: u64,
    /// Run-level HTTP retries, summed over every role.
    pub http_retries: u64,
    /// The spec pass, when it was reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_pass: Option<PassMetrics>,
    /// The tickets pass, when it was reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tickets_pass: Option<PassMetrics>,
    /// The triage pass, when it was reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage: Option<TriageMetrics>,
    /// The ordered, one-based queue-round records.
    pub queue_rounds: Vec<QueueRoundRecord>,
    /// The transition-gate aggregate.
    pub transition_gate: TransitionGateMetrics,
    /// The ordered, one-based review-round records.
    pub review_rounds: Vec<ReviewRoundMetrics>,
    /// The summary pass, when it was reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<SummaryMetrics>,
    /// The per-role provider usage rolled up from the trajectories.
    pub provider_roles: Vec<ProviderRoleMetrics>,
    /// The run-level estimated cost, when at least one used role was priced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    /// How a dirty working tree before the run started was handled, when it
    /// was handled at all: a clean-start run omits the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_handling: Option<DirtyHandling>,
}

impl RunMetrics {
    /// Seed the active provider-role models from the configuration routing.
    pub(crate) fn record_provider_models(&mut self, config: &Config) {
        self.provider_models = config
            .active_provider_models()
            .into_iter()
            .map(|(role, model)| (role.to_string(), model.to_string()))
            .collect();
    }

    /// Replace the per-role usage records and recompute the run-level totals
    /// from them with saturating addition.
    pub(crate) fn record_provider_roles(&mut self, roles: Vec<ProviderRoleMetrics>) {
        self.http_requests = roles
            .iter()
            .fold(0u64, |total, role| total.saturating_add(role.http_requests));
        self.http_retries = roles
            .iter()
            .fold(0u64, |total, role| total.saturating_add(role.http_retries));
        let mut total = 0.0f64;
        let mut priced = false;
        for role in &roles {
            if let Some(cost) = role.estimated_cost_usd {
                total += cost;
                priced = true;
            }
        }
        self.estimated_cost_usd = priced.then_some(total);
        self.provider_roles = roles;
    }
}

/// The plan interview's accumulated measurements across pre-handoff retries.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanInterviewMetrics {
    /// The nonblank sent turns.
    pub turns: u64,
    /// The accumulated ask intervals, in whole milliseconds.
    pub elapsed_ms: u64,
}

/// One unattended pass's measurements and stable outcome.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PassMetrics {
    /// The pass's measured interval, in whole milliseconds.
    pub elapsed_ms: u64,
    /// The final pass outcome.
    pub outcome: PassOutcome,
    /// Whether a fresh-session retry ran after the first attempt failed.
    pub retried: bool,
    /// The first attempt's reason, present only when a retry ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_reason: Option<String>,
    /// Whether the final pass handed off successfully.
    pub succeeded: bool,
}

/// The triage pass's measurements, including the report-derived counts and the
/// queue authorization only a report can supply.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TriageMetrics {
    /// The pass measurements, flattened into the same record.
    #[serde(flatten)]
    pub pass: PassMetrics,
    /// One classification per draft ticket, when a report exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_count: Option<u64>,
    /// Draft tickets ready for the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready_count: Option<u64>,
    /// Draft tickets already done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_count: Option<u64>,
    /// Draft tickets in every other (blocked) state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_count: Option<u64>,
    /// The exact queue-authorization answer, when a report exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_authorized: Option<bool>,
    /// Whether a ticket-repair attempt ran, when the repair flow ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_attempted: Option<bool>,
    /// Whether the ticket-repair attempt succeeded, when one ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_succeeded: Option<bool>,
}

/// One review round's measurements and stable convergence outcome.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewRoundMetrics {
    /// The one-based review round.
    pub round: u64,
    /// The pass's measured interval, in whole milliseconds.
    pub elapsed_ms: u64,
    /// The review round's convergence outcome.
    pub outcome: ReviewRoundOutcome,
    /// Whether a fresh-session retry ran after the first attempt failed.
    pub retried: bool,
    /// The first attempt's reason, present only when a retry ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_reason: Option<String>,
    /// Whether the pass handed off a valid review report.
    pub succeeded: bool,
    /// Findings in the report, when the round produced one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings: Option<u64>,
    /// Fix tickets the report emitted, when the round produced one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixes: Option<u64>,
}

/// The transition-gate aggregate across the run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransitionGateMetrics {
    /// The gate runs.
    pub runs: u64,
    /// The gate invocations that returned an error.
    pub failures: u64,
    /// The gate's accumulated measured interval, in whole milliseconds.
    pub elapsed_ms: u64,
}

/// The summary pass's measurements and stable outcome.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SummaryMetrics {
    /// The whole pass interval, in whole milliseconds.
    pub elapsed_ms: u64,
    /// The final summary outcome.
    pub outcome: SummaryOutcome,
    /// The non-absent candidates generated, including rejected ones.
    pub candidates_generated: u64,
    /// Whether a candidate was accepted.
    pub accepted: bool,
    /// Rejected-candidate categories, in candidate order.
    pub rejected_candidates: Vec<SummaryRejectionCategory>,
}
/// One provider role's aggregated trajectory usage.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProviderRoleMetrics {
    /// The canonical trajectory role.
    pub role: String,
    /// The role's configured model name.
    pub model: String,
    /// The number of trajectory invocations.
    pub invocations: u64,
    /// The total tool steps.
    pub steps: u64,
    /// The total HTTP requests.
    pub http_requests: u64,
    /// The total HTTP retries.
    pub http_retries: u64,
    /// The token usage fields, flattened into the same record.
    #[serde(flatten)]
    pub usage: TokenUsage,
    /// The role's priced estimate, when its routing was priced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

impl ProviderRoleMetrics {
    /// Fold one trajectory's usage into this role record with saturating
    /// addition for every counter and token field.
    fn add(&mut self, record: &TrajectoryRecord) {
        self.invocations = self.invocations.saturating_add(1);
        self.steps = self.steps.saturating_add(record.steps_taken);
        self.http_requests = self
            .http_requests
            .saturating_add(record.telemetry.provider_send_attempts);
        self.http_retries = self
            .http_retries
            .saturating_add(record.telemetry.transient_retries);
        self.usage.input_tokens = self
            .usage
            .input_tokens
            .saturating_add(record.telemetry.token_usage.input_tokens);
        self.usage.cached_input_tokens = self
            .usage
            .cached_input_tokens
            .saturating_add(record.telemetry.token_usage.cached_input_tokens);
        self.usage.output_tokens = self
            .usage
            .output_tokens
            .saturating_add(record.telemetry.token_usage.output_tokens);
        self.usage.reasoning_tokens = self
            .usage
            .reasoning_tokens
            .saturating_add(record.telemetry.token_usage.reasoning_tokens);
    }

    /// Price this role's usage from its configured routing only.
    fn price(&mut self, config: &Config) {
        let (input, cached, output) = role_rates(config, &self.role);
        self.estimated_cost_usd = self.usage.estimate_cost_usd(input, cached, output);
    }
}

/// One measured queue round, carrying the queue's own metrics under the stable
/// metrics key.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueRoundRecord {
    /// The one-based round number.
    pub round: u64,
    /// The round's stable outcome label.
    pub outcome: QueueRoundOutcome,
    /// The queue round's existing measurements.
    pub metrics: QueueRoundMetrics,
}

impl QueueRoundRecord {
    /// Attach one queue round's number, outcome and measurements.
    pub(crate) fn new(
        round: u64,
        outcome: QueueRoundOutcome,
        metrics: QueueRoundMetrics,
    ) -> QueueRoundRecord {
        QueueRoundRecord {
            round,
            outcome,
            metrics,
        }
    }
}

/// The queue round's stable outcome vocabulary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueRoundOutcome {
    /// Every ticket resolved.
    #[default]
    Resolved,
    /// The queue drained without resolving every ticket.
    Incomplete,
    /// The queue stopped on a ticket.
    Stopped,
}

/// The review round's stable outcome vocabulary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRoundOutcome {
    /// The review passed.
    #[default]
    Passed,
    /// Fix tickets were queued.
    FixesQueued,
    /// The pass ended its turn without a report.
    TurnEnd,
    /// The pass failed.
    Failed,
    /// The circuit breaker stopped the run.
    #[serde(rename = "circuit_broken")]
    CircuitBroken,
    /// The round cap stopped the run.
    RoundCapReached,
}
/// The summary-rejection categories, in wire vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryRejectionCategory {
    /// An absent or empty final answer.
    Empty,
    /// A fenced code block around the answer.
    MarkdownFence,
    /// A generated ticket id reproduced in the answer.
    GeneratedTicketId,
    /// A disallowed Refs footer.
    RefsFooter,
    /// An empty body.
    EmptyBody,
    /// A disallowed footer.
    InvalidFooter,
    /// A missing blank line between the header and the body.
    MissingBlankLine,
    /// A line over the limit.
    LineOverLimit,
    /// An invalid header or preamble.
    InvalidHeaderOrPreamble,
}

/// Floor a duration to whole milliseconds and convert it without wrapping. A
/// duration beyond the u64 millisecond range saturates.
pub fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Aggregate every usable <dir>/*.traj.json file by canonical provider role.
///
/// Files are read in lexical filename order, and roles are returned in the
/// order their first usable file appears. A missing directory is an empty
/// result. An unreadable, malformed or otherwise unusable entry is skipped with
/// a warning and never aborts the aggregation.
pub fn collect_trajectory_usage(
    dir: &Path,
    config: &Config,
) -> Result<Vec<ProviderRoleMetrics>, io::Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn_unusable(dir, &error.to_string());
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(TRAJECTORY_SUFFIX) {
            files.push((name, entry.path()));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));

    // Only the roles the configured routing actually serves may appear. The
    // configured model is the artifact's model, never the trajectory's wire
    // echo of it.
    let active = config.active_provider_models();
    let mut roles: Vec<ProviderRoleMetrics> = Vec::new();
    for (name, path) in files {
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                warn_unusable(&path, "not a regular file");
                continue;
            }
            Err(error) => {
                warn_unusable(&path, &error.to_string());
                continue;
            }
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                warn_unusable(&path, &error.to_string());
                continue;
            }
        };
        let record: TrajectoryRecord = match serde_json::from_slice(&bytes) {
            Ok(record) => record,
            Err(error) => {
                warn_unusable(&path, &format!("{name}: {error}"));
                continue;
            }
        };
        let Some(role) = record.role.as_deref().and_then(canonical_role) else {
            warn_unusable(&path, "no canonical provider role");
            continue;
        };
        if record
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .is_none()
        {
            warn_unusable(&path, "no provider model");
            continue;
        }
        let Some((_, configured_model)) = active.iter().find(|(active, _)| *active == role) else {
            warn_unusable(&path, "the role is not active in the configured mode");
            continue;
        };

        let index = match roles.iter().position(|existing| existing.role == role) {
            Some(index) => index,
            None => {
                roles.push(ProviderRoleMetrics {
                    role: role.to_string(),
                    model: (*configured_model).to_string(),
                    ..ProviderRoleMetrics::default()
                });
                roles.len() - 1
            }
        };
        roles[index].add(&record);
    }

    for metrics in &mut roles {
        metrics.price(config);
    }
    Ok(roles)
}

/// Resolve one canonical role's configured rates through the configuration's
/// own phase routing, so pricing can never borrow another role's rates.
///
/// A role that no phase currently routes (a stale trajectory from another
/// mode) has no configured rates and therefore stays unpriced.
fn role_rates(config: &Config, role: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
    if !config.has_provider_role(role) {
        return (None, None, None);
    }
    let phase = ROUTE_PHASES
        .iter()
        .copied()
        .find(|phase| config.provider_role(*phase) == role);
    match phase {
        Some(phase) => (
            config.input_price(phase),
            config.cached_input_price(phase),
            config.output_price(phase),
        ),
        None => (None, None, None),
    }
}

/// One trajectory file's fields that contribute to the metrics rollup. Every
/// field defaults, so telemetry an older trajectory omitted simply adds zero.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TrajectoryRecord {
    role: Option<String>,
    model: Option<String>,
    steps_taken: u64,
    telemetry: TrajectoryTelemetry,
}

/// The trajectory telemetry counters and usage that the rollup consumes.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TrajectoryTelemetry {
    provider_send_attempts: u64,
    transient_retries: u64,
    token_usage: TrajectoryUsage,
}

/// A permissive copy of the provider token counters, defaulted field by field.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TrajectoryUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
}

impl From<TrajectoryUsage> for TokenUsage {
    fn from(usage: TrajectoryUsage) -> Self {
        TokenUsage {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        }
    }
}

/// The canonical provider-role name a trajectory carries, or None when the
/// value is not one of the three roles the configuration routes.
fn canonical_role(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "mid" => Some("mid"),
        "giga" => Some("giga"),
        "smoll" => Some("smoll"),
        _ => None,
    }
}

/// Report one unusable trajectory entry without letting the diagnostic itself
/// fail the best-effort aggregation.
fn warn_unusable(path: &Path, reason: &str) {
    let _ = crate::status::shared().stderr_log(&format!(
        "[WARN] skipping unusable trajectory {}: {reason}",
        path.display()
    ));
}

/// Persist metrics as pretty JSON at the top of dir, but only when the
/// resolved directory lies beneath an exact .ejaj path component.
///
/// Returns whether a file was written. A lookalike such as .ejaj-extra is an
/// ordinary destination and is left alone.
pub fn persist_run_metrics(root: &Path, dir: &Path, metrics: &RunMetrics) -> io::Result<bool> {
    let destination = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        root.join(dir)
    };
    if crate::tools::ejaj_ancestor(&destination).is_none() {
        return Ok(false);
    }
    fs::create_dir_all(&destination)?;
    let payload = serde_json::to_vec_pretty(metrics)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    fs::write(destination.join(METRICS_FILE_NAME), payload)?;
    Ok(true)
}

/// The directory a caller with no explicit diagnostic path gets: the .ejaj
/// corpus beneath the working directory.
const DEFAULT_CORPUS_DIR: &str = ".ejaj";

/// What one diagnosis was asked to summarize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnoseTarget {
    /// A corpus root whose direct children are session directories.
    Corpus(PathBuf),
    /// One session directory holding a run's artifacts.
    Session(PathBuf),
}

impl DiagnoseTarget {
    /// The directory this target holds, exactly as it was resolved.
    pub fn path(&self) -> &Path {
        match self {
            Self::Corpus(path) | Self::Session(path) => path,
        }
    }
}

/// The entry names, in fixed order, that mark a directory as one session.
///
/// Presence alone decides, so a marker is recognized whatever kind of entry
/// carries its name.
const SESSION_MARKERS: [&str; 10] = [
    METRICS_FILE_NAME,
    "plan.md",
    "spec.md",
    "ticket-triage.md",
    "queue-report.md",
    "review.md",
    "change-summary.md",
    "trajectories",
    "tickets",
    "tools-output",
];

/// Whether the directory holds any session marker.
fn has_session_marker(dir: &Path) -> bool {
    SESSION_MARKERS
        .iter()
        .any(|marker| fs::symlink_metadata(dir.join(marker)).is_ok())
}

/// Resolve the directory one diagnosis reads.
///
/// No path means the working directory's .ejaj corpus, which resolves the same
/// whether or not an uninitialized repository has created it yet. An explicit
/// path must be a readable directory -- the read attempt itself is the check,
/// so a missing path, a regular file and a directory the caller may not list
/// each return their own error unchanged -- and is then classified by its
/// session markers.
pub fn resolve_diagnose_target(path: Option<&Path>) -> io::Result<DiagnoseTarget> {
    let Some(path) = path else {
        return Ok(DiagnoseTarget::Corpus(PathBuf::from(DEFAULT_CORPUS_DIR)));
    };
    fs::read_dir(path)?;
    Ok(if has_session_marker(path) {
        DiagnoseTarget::Session(path.to_path_buf())
    } else {
        DiagnoseTarget::Corpus(path.to_path_buf())
    })
}

/// Render a deterministic offline Markdown scorecard over the direct child
/// session directories of one corpus.
///
/// Only direct child directories are considered, in lexical order. A session
/// without a metrics document is ignored; a present document that cannot be
/// read, is not a regular file, does not decode, or does not carry the current
/// schema version is counted once as skipped so every usable sibling still
/// contributes. A not-found corpus root renders the same valid zero-run report
/// as an empty one, while any other corpus-root read error is returned.
pub fn render_corpus_report(dir: &Path) -> io::Result<String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(CorpusAccumulator::default().render());
        }
        Err(error) => return Err(error),
    };

    let mut sessions = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sessions.push((entry.file_name(), entry.path()));
        }
    }
    sessions.sort_by(|left, right| left.0.cmp(&right.0));

    let mut accumulator = CorpusAccumulator::default();
    for (_, session) in sessions {
        match read_session_metrics(&session) {
            SessionMetrics::Usable(metrics) => accumulator.add(&metrics),
            SessionMetrics::Absent => {}
            SessionMetrics::Unusable => {
                accumulator.skipped_files = accumulator.skipped_files.saturating_add(1);
            }
        }
    }
    Ok(accumulator.render())
}

/// One direct child session directory's metrics-document disposition.
enum SessionMetrics {
    /// The session has no metrics document, so it is neither analyzed nor
    /// skipped.
    Absent,
    /// The session's present metrics document cannot be analyzed.
    Unusable,
    /// The session's present metrics document is a usable version-2 run.
    Usable(Box<RunMetrics>),
}

/// Read one session's metrics document and classify it without ever aborting
/// the surrounding corpus scan.
fn read_session_metrics(session: &Path) -> SessionMetrics {
    let path = session.join(METRICS_FILE_NAME);
    let presence = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return SessionMetrics::Absent,
        Err(_) => return SessionMetrics::Unusable,
    };
    let metadata = if presence.file_type().is_symlink() {
        match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => return SessionMetrics::Unusable,
        }
    } else {
        presence
    };
    if !metadata.is_file() {
        return SessionMetrics::Unusable;
    }
    let Ok(bytes) = fs::read(&path) else {
        return SessionMetrics::Unusable;
    };
    let metrics: RunMetrics = match serde_json::from_slice(&bytes) {
        Ok(metrics) => metrics,
        Err(_) => return SessionMetrics::Unusable,
    };
    if metrics.schema_version != METRICS_SCHEMA_VERSION {
        return SessionMetrics::Unusable;
    }
    SessionMetrics::Usable(Box::new(metrics))
}

/// The handoff files a session may carry, in the digest's fixed order.
const HANDOFF_ARTIFACTS: [&str; 6] = [
    "plan.md",
    "spec.md",
    "ticket-triage.md",
    "queue-report.md",
    "review.md",
    "change-summary.md",
];

/// One session digest's accumulated Markdown lines.
#[derive(Default)]
struct SessionDigestAccumulator {
    /// The digest lines, joined with newlines when rendering completes.
    lines: Vec<String>,
}

impl SessionDigestAccumulator {
    /// The fixed digest document with exactly one trailing newline.
    fn render(mut self, dir: &Path) -> String {
        self.lines.push("# Session Digest".to_string());
        push_artifact_inventory(&mut self.lines, dir);
        push_terminal_state(&mut self.lines, dir);
        push_queue_status(&mut self.lines, dir);
        let trajectories = scan_digest_trajectories(dir);
        push_trajectories(&mut self.lines, &trajectories);
        push_error_samples(&mut self.lines, &trajectories.samples);
        push_spill_inventory(&mut self.lines, dir);
        let mut digest = self.lines.join("\n");
        digest.push('\n');
        digest
    }
}

/// Render a bounded, deterministic Markdown digest of one session directory.
///
/// Only the initial directory read can fail: a path that is not a directory or
/// that the caller may not list returns its own read error unchanged. Every
/// optional artifact inside a readable session is tolerated -- absent,
/// malformed, unsupported and non-regular documents are noted rather than
/// aborting the digest, so the fixed section order always renders with exactly
/// one trailing newline.
pub fn render_session_digest(dir: &Path) -> io::Result<String> {
    fs::read_dir(dir)?;
    Ok(SessionDigestAccumulator::default().render(dir))
}

/// Render the offline diagnostic document one resolved target calls for.
///
/// A session target renders exactly that session's digest, so a path that is
/// not a readable directory returns the session digest's own read error
/// unchanged rather than any fallback document. A corpus target renders the
/// corpus report followed by its recent-sessions section.
pub fn render_diagnostic_digest(target: &DiagnoseTarget) -> io::Result<String> {
    match target {
        DiagnoseTarget::Session(path) => render_session_digest(path),
        DiagnoseTarget::Corpus(path) => render_corpus_diagnostic_digest(path),
    }
}

/// Render the diagnostic document one corpus diagnosis should read, enriching
/// the deterministic digest with semantic triage only when it can pay off.
///
/// The classifier is consulted only for a corpus target when one is configured
/// and the corpus holds at least the batch floor of direct child session
/// directories. Every other case -- a single-session target, no configured
/// classifier, or fewer than [`MIN_DECIDE_BATCH_ITEMS`] child sessions,
/// including a missing corpus root -- renders the plain digest directly and
/// sends no request at all, and neither does a corpus whose every session
/// state cannot be built. A batch with at least one interpreted success renders
/// the deterministic prefix plus the three semantic sections over that
/// successful subset only. A batch whose every item fails -- a transport error,
/// an API error status, or an unusable answer set -- degrades to the
/// deterministic digest with exactly one warning through the process-wide
/// status coordinator, and still returns Ok. A deterministic render that fails,
/// and a corpus root that cannot be listed, return that own error unchanged
/// instead of a fallback document.
pub fn render_enriched_diagnostic_digest(
    target: &DiagnoseTarget,
    config: &Config,
) -> io::Result<String> {
    let Some(handle) = config.jeff_decision_handle() else {
        return render_diagnostic_digest(target);
    };
    let DiagnoseTarget::Corpus(dir) = target else {
        return render_diagnostic_digest(target);
    };
    let sessions = collect_child_sessions(dir)?;
    if sessions.len() < MIN_DECIDE_BATCH_ITEMS {
        return render_diagnostic_digest(target);
    }
    let states = build_triage_states(&sessions);
    if states.is_empty() {
        return render_diagnostic_digest(target);
    }
    let values: Vec<serde_json::Value> = states.iter().map(|(_, _, state)| state.clone()).collect();
    let results = handle.decide_batch(&values, &triage_questions());
    let classified = interpret_answers(&states, results);
    let plain = render_diagnostic_digest(target)?;
    if classified.is_empty() {
        let _ = crate::status::shared().stderr_log(
            "[WARN] the Jeff triage batch produced no usable classifications; rendering the deterministic digest without semantic triage",
        );
        return Ok(plain);
    }
    let mut lines: Vec<String> = plain.lines().map(str::to_string).collect();
    push_semantic_sections(&mut lines, &classified, config.jeff_input_price())?;
    let mut digest = lines.join("\n");
    digest.push('\n');
    Ok(digest)
}

/// One successfully interpreted session classification.
struct ClassifiedSession {
    /// The session directory's entry name.
    name: String,
    /// The session directory's full path, for reading its exemplar digest.
    path: PathBuf,
    /// The classifier's silent-defect probability.
    silent_defect: f64,
    /// The classifier's validated failure locus.
    failure_locus: String,
    /// The classifier's diagnostic-value score.
    diagnostic_value: f64,
    /// The Jeff input tokens this response reported.
    input_tokens: u64,
    /// Whether the session's terminal outcome is nominally complete.
    nominally_complete: bool,
}

/// The six failure-locus ids and their choice descriptions, in their fixed
/// vocabulary order.
const FAILURE_LOCI: [(&str, &str); 6] = [
    (
        "healthy",
        "The session shows no defect or actionable friction.",
    ),
    (
        "plan_scope",
        "The plan's scope, decomposition, or acceptance criteria were wrong.",
    ),
    (
        "ticket_slicing",
        "The ticket breakdown or ordering made the work unexecutable.",
    ),
    (
        "code_gate",
        "The code or its verification gate rejected otherwise sound work.",
    ),
    (
        "context_compaction",
        "Compaction or context loss dropped required information.",
    ),
    (
        "provider_tool",
        "The provider or a tool failed independently of the work.",
    ),
];

/// Interpret each successful answer into a classified session.
///
/// A failed result, or one missing any of the three answers or carrying one of
/// the wrong kind, contributes no classification. The failure locus must be one
/// of the six known ids. Nominally complete means the session's own metrics
/// document reports [`TerminalOutcome::Complete`].
fn interpret_answers(
    sessions: &[(String, PathBuf, serde_json::Value)],
    results: Vec<Result<DecisionResponse, String>>,
) -> Vec<ClassifiedSession> {
    let mut classified = Vec::new();
    for ((name, path, _), result) in sessions.iter().zip(results) {
        let Ok(response) = result else {
            continue;
        };
        let Some((silent_defect, failure_locus, diagnostic_value)) = interpret_response(&response)
        else {
            continue;
        };
        let nominally_complete = matches!(
            read_session_metrics(path),
            SessionMetrics::Usable(metrics)
                if metrics.terminal_outcome == TerminalOutcome::Complete
        );
        classified.push(ClassifiedSession {
            name: name.clone(),
            path: path.clone(),
            silent_defect,
            failure_locus,
            diagnostic_value,
            input_tokens: response.usage.input_tokens,
            nominally_complete,
        });
    }
    classified
}

/// Read the three demanded answers, validating each kind and the locus value.
fn interpret_response(response: &DecisionResponse) -> Option<(f64, String, f64)> {
    let silent_defect = match response.answers.get("silent_defect") {
        Some(DecisionAnswer::Bool { probability }) => *probability,
        _ => return None,
    };
    let failure_locus = match response.answers.get("failure_locus") {
        Some(DecisionAnswer::Choice { choice, .. })
            if FAILURE_LOCI.iter().any(|(id, _)| id == choice) =>
        {
            choice.clone()
        }
        _ => return None,
    };
    let diagnostic_value = match response.answers.get("diagnostic_value") {
        Some(DecisionAnswer::Score { score, .. }) => *score,
        _ => return None,
    };
    Some((silent_defect, failure_locus, diagnostic_value))
}

/// The silent-defect probability at which a nominally complete session is
/// flagged false-green.
const SILENT_DEFECT_FLAG_THRESHOLD: f64 = 0.70;

/// The most cluster-diverse exemplars the semantic sections expand, before the
/// separately appended top flagged false-green session.
const EXEMPLAR_BUDGET: usize = 3;

/// Whether one classification is a flagged false-green: nominally complete
/// with a silent-defect probability at or above the threshold.
fn is_flagged_false_green(session: &ClassifiedSession) -> bool {
    session.nominally_complete && session.silent_defect >= SILENT_DEFECT_FLAG_THRESHOLD
}

/// Append the semantic sections in their fixed order.
fn push_semantic_sections(
    lines: &mut Vec<String>,
    sessions: &[ClassifiedSession],
    input_price: Option<f64>,
) -> io::Result<()> {
    push_semantic_triage(lines, sessions, input_price);
    push_flagged_false_greens(lines, sessions);
    push_semantic_exemplars(lines, sessions)
}

/// Append the per-locus counts, summed input tokens and, only when the
/// classifier is priced, the estimated input cost.
fn push_semantic_triage(
    lines: &mut Vec<String>,
    sessions: &[ClassifiedSession],
    input_price: Option<f64>,
) {
    push_heading(lines, "## Semantic Corpus Triage");
    lines.push(format!("- Classified sessions: {}", sessions.len()));
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    for session in sessions {
        let count = counts.entry(session.failure_locus.as_str()).or_insert(0);
        *count = count.saturating_add(1);
    }
    for (locus, _) in FAILURE_LOCI {
        if let Some(count) = counts.get(locus).copied().filter(|count| *count > 0) {
            lines.push(format!("- {locus}: {count}"));
        }
    }
    let input_tokens = sessions.iter().fold(0u64, |total, session| {
        total.saturating_add(session.input_tokens)
    });
    lines.push(format!("- Jeff input tokens: {input_tokens}"));
    if let Some(rate) = input_price {
        let cost = input_tokens as f64 * rate / 1_000_000.0;
        lines.push(format!("- Estimated cost: {}", cost_total(cost, true)));
    }
}

/// Append the flagged false-green sessions, highest probability first and then
/// by ascending name.
fn push_flagged_false_greens(lines: &mut Vec<String>, sessions: &[ClassifiedSession]) {
    push_heading(lines, "## Flagged False-Green Sessions");
    let mut flagged: Vec<&ClassifiedSession> = sessions
        .iter()
        .filter(|session| is_flagged_false_green(session))
        .collect();
    if flagged.is_empty() {
        lines.push("- None flagged.".to_string());
        return;
    }
    flagged.sort_by(|left, right| {
        right
            .silent_defect
            .total_cmp(&left.silent_defect)
            .then_with(|| left.name.cmp(&right.name))
    });
    for session in flagged {
        lines.push(format!(
            "- {}: silent-defect probability {:.2}",
            session.name, session.silent_defect
        ));
    }
}

/// Append each chosen exemplar's heading and full session digest.
fn push_semantic_exemplars(
    lines: &mut Vec<String>,
    sessions: &[ClassifiedSession],
) -> io::Result<()> {
    push_heading(lines, "## Semantic Exemplars");
    let selected = select_exemplars(sessions);
    if selected.is_empty() {
        lines.push("- None selected.".to_string());
        return Ok(());
    }
    lines.push(
        "The following sessions carry the highest diagnostic value across distinct failure loci and are expanded verbatim below."
            .to_string(),
    );
    for index in selected {
        let session = &sessions[index];
        push_heading(
            lines,
            &format!(
                "### {} ({}, diagnostic_value {:.2})",
                session.name, session.failure_locus, session.diagnostic_value
            ),
        );
        let expansion = render_session_digest(&session.path)?;
        lines.extend(expansion.lines().map(str::to_string));
    }
    Ok(())
}

/// Select the exemplar indexes: the best non-healthy session in each locus
/// cluster, ordered by descending diagnostic value and then ascending name,
/// capped at [`EXEMPLAR_BUDGET`], plus the best flagged false-green session
/// when it is not already selected.
fn select_exemplars(sessions: &[ClassifiedSession]) -> Vec<usize> {
    let mut best_by_locus: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, session) in sessions.iter().enumerate() {
        if session.failure_locus == "healthy" {
            continue;
        }
        let locus = session.failure_locus.as_str();
        let replace = match best_by_locus.get(locus) {
            Some(&best) => exemplar_is_better(session, &sessions[best]),
            None => true,
        };
        if replace {
            best_by_locus.insert(locus, index);
        }
    }
    let mut selected: Vec<usize> = best_by_locus.into_values().collect();
    selected.sort_by(|&left, &right| {
        sessions[right]
            .diagnostic_value
            .total_cmp(&sessions[left].diagnostic_value)
            .then_with(|| sessions[left].name.cmp(&sessions[right].name))
    });
    selected.truncate(EXEMPLAR_BUDGET);
    let top_flagged = sessions
        .iter()
        .enumerate()
        .filter(|(_, session)| is_flagged_false_green(session))
        .min_by(|(_, left), (_, right)| {
            right
                .silent_defect
                .total_cmp(&left.silent_defect)
                .then_with(|| left.name.cmp(&right.name))
        });
    if let Some((flagged, _)) = top_flagged
        && !selected.contains(&flagged)
    {
        selected.push(flagged);
    }
    selected
}

/// Whether one candidate outranks the current cluster best: a greater
/// diagnostic value, or an equal one and a lexicographically smaller name.
fn exemplar_is_better(candidate: &ClassifiedSession, current: &ClassifiedSession) -> bool {
    match candidate
        .diagnostic_value
        .total_cmp(&current.diagnostic_value)
    {
        Ordering::Greater => true,
        Ordering::Equal => candidate.name < current.name,
        Ordering::Less => false,
    }
}

/// The largest serialized compact triage state one session may contribute.
const TRIAGE_STATE_MAX_BYTES: usize = 4096;

/// The state fields a builder may shorten to keep the whole state under the
/// byte cap.
const TRIAGE_SHRINKABLE_FIELDS: [&str; 3] = ["terminal", "plan_heading", "change_summary_heading"];

/// Build one compact state per usable session, newest-first and capped.
///
/// The candidate slice is sorted by descending lexical session name before the
/// batch cap is applied, so the newest sessions always win. A session whose
/// metrics are absent or unusable, or whose state cannot fit the byte cap,
/// contributes no state rather than aborting the batch.
fn build_triage_states(sessions: &[ChildSession]) -> Vec<(String, PathBuf, serde_json::Value)> {
    let mut newest: Vec<&ChildSession> = sessions.iter().collect();
    newest.sort_by(|left, right| right.name.cmp(&left.name));
    newest
        .into_iter()
        .take(MAX_DECIDE_BATCH_ITEMS)
        .filter_map(|session| {
            build_session_state(&session.name, &session.path)
                .map(|state| (session.name.clone(), session.path.clone(), state))
        })
        .collect()
}

/// Build one session's compact, size-capped classifier state.
///
/// A session with no usable metrics document has no state. The object always
/// carries the session name and the stable terminal label, then adds the
/// phase/pass outcomes and queue/review round counts that explain the run, the
/// saturating trajectory aggregates, whether a downstream retry marker appears
/// in any transcript, and the first plan and change-summary headings when the
/// session carries them.
fn build_session_state(name: &str, dir: &Path) -> Option<serde_json::Value> {
    let SessionMetrics::Usable(metrics) = read_session_metrics(dir) else {
        return None;
    };
    let aggregates = aggregate_session_trajectories(dir);
    let mut state = serde_json::Map::new();
    insert_state_string(&mut state, "session", name);
    insert_state_string(&mut state, "terminal", &terminal_label(&metrics));
    if let Some(phases) = phase_outcomes(&metrics) {
        state.insert("phase_outcomes".to_string(), phases);
    }
    state.insert(
        "queue_rounds".to_string(),
        serde_json::Value::from(metrics.queue_rounds.len()),
    );
    state.insert(
        "review_rounds".to_string(),
        serde_json::Value::from(metrics.review_rounds.len()),
    );
    state.insert(
        "steps".to_string(),
        serde_json::Value::from(aggregates.steps),
    );
    state.insert(
        "tool_failures".to_string(),
        serde_json::Value::from(aggregates.tool_failures),
    );
    state.insert(
        "compactions".to_string(),
        serde_json::Value::from(aggregates.compactions),
    );
    state.insert(
        "downstream_retry".to_string(),
        serde_json::Value::Bool(session_has_downstream_retry(dir)),
    );
    if let Some(heading) = read_heading(&dir.join("plan.md")) {
        insert_state_string(&mut state, "plan_heading", &heading);
    }
    if let Some(heading) = read_heading(&dir.join("change-summary.md")) {
        insert_state_string(&mut state, "change_summary_heading", &heading);
    }
    fit_state_to_limit(&mut state).then_some(serde_json::Value::Object(state))
}

/// The three triage questions, in their fixed order.
fn triage_questions() -> Vec<DecisionQuestion> {
    vec![
        DecisionQuestion::Bool {
            name: "silent_defect".to_string(),
            instructions: "Decide whether this session silently dropped planned scope or masked a defect while reporting completion.".to_string(),
            true_criteria: "A completed-looking run lost planned scope, skipped promised work, or hid a failure.".to_string(),
            false_criteria: "The run's outcome and reported work are consistent with its plan and evidence.".to_string(),
        },
        DecisionQuestion::Choice {
            name: "failure_locus".to_string(),
            instructions: "Choose the earliest locus that best explains this session's friction or failure.".to_string(),
            choices: FAILURE_LOCI
                .iter()
                .map(|(id, description)| ((*id).to_string(), (*description).to_string()))
                .collect(),
        },
        DecisionQuestion::Score {
            name: "diagnostic_value".to_string(),
            instructions: "Rate the forensic value of inspecting this session in full, from one to five.".to_string(),
            criteria: vec![
                "Level 1: no useful diagnostic signal".to_string(),
                "Level 2: minor diagnostic signal".to_string(),
                "Level 3: moderate diagnostic signal".to_string(),
                "Level 4: strong diagnostic signal".to_string(),
                "Level 5: essential forensic evidence".to_string(),
            ],
        },
    ]
}

/// Insert one string field into a state object.
fn insert_state_string(
    state: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &str,
) {
    state.insert(
        key.to_string(),
        serde_json::Value::String(value.to_string()),
    );
}

/// The reached phases and passes, keyed by their stable role label, or None
/// when the run reached none of them.
fn phase_outcomes(metrics: &RunMetrics) -> Option<serde_json::Value> {
    let mut phases = serde_json::Map::new();
    if let Some(pass) = &metrics.spec_pass {
        insert_state_string(&mut phases, "spec", pass_outcome_label(pass.outcome));
    }
    if let Some(pass) = &metrics.tickets_pass {
        insert_state_string(&mut phases, "tickets", pass_outcome_label(pass.outcome));
    }
    if let Some(triage) = &metrics.triage {
        insert_state_string(
            &mut phases,
            "triage",
            pass_outcome_label(triage.pass.outcome),
        );
    }
    if let Some(summary) = &metrics.summary {
        insert_state_string(
            &mut phases,
            "summary",
            summary_outcome_label(summary.outcome),
        );
    }
    (!phases.is_empty()).then_some(serde_json::Value::Object(phases))
}

/// Read the first Markdown heading line a handoff document carries, or None
/// when the document is absent, unreadable, or has no non-empty heading.
fn read_heading(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .map(str::trim)
        .find(|line| {
            line.starts_with('#')
                && line
                    .chars()
                    .any(|character| !character.is_whitespace() && character != '#')
        })
        .map(str::to_string)
}

/// Whether any readable trajectory transcript carries the downstream retry
/// marker.
fn session_has_downstream_retry(dir: &Path) -> bool {
    let trajectories = dir.join("trajectories");
    let Ok(entries) = fs::read_dir(&trajectories) else {
        return false;
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(TRAJECTORY_SUFFIX) {
            files.push(entry.path());
        }
    }
    files.sort();
    files.iter().any(|path| {
        read_digest_trajectory(path).is_some_and(|record| {
            record.messages.iter().any(|message| {
                message
                    .content
                    .as_deref()
                    .is_some_and(|content| content.contains(DOWNSTREAM_RETRY_MARKER))
            })
        })
    })
}

/// Shorten the state's longest shrinkable field until the serialized object
/// fits the cap, reporting whether it fits.
fn fit_state_to_limit(state: &mut serde_json::Map<String, serde_json::Value>) -> bool {
    loop {
        let Ok(encoded) = serde_json::to_vec(state) else {
            return false;
        };
        if encoded.len() <= TRIAGE_STATE_MAX_BYTES {
            return true;
        }
        let Some(field) = longest_shrinkable_field(state) else {
            return false;
        };
        if !shrink_state_field(state, field) {
            return false;
        }
    }
}

/// The shrinkable string field with the most bytes, or None when every one is
/// already empty.
fn longest_shrinkable_field(
    state: &serde_json::Map<String, serde_json::Value>,
) -> Option<&'static str> {
    TRIAGE_SHRINKABLE_FIELDS
        .iter()
        .copied()
        .filter_map(|field| {
            state
                .get(field)
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
                .map(|text| (field, text.len()))
        })
        .max_by_key(|(_, length)| *length)
        .map(|(field, _)| field)
}

/// Halve one state string field on a character boundary.
fn shrink_state_field(state: &mut serde_json::Map<String, serde_json::Value>, field: &str) -> bool {
    let Some(text) = state.get(field).and_then(serde_json::Value::as_str) else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    let end = floor_char_boundary(text, text.len() / 2);
    state.insert(
        field.to_string(),
        serde_json::Value::String(text[..end].to_string()),
    );
    true
}

/// The largest prefix boundary at or below an index, so a string is never cut
/// inside a multi-byte character.
fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// One direct child session directory of a corpus.
struct ChildSession {
    /// The session directory's entry name, used for lexical ordering.
    name: String,
    /// The session directory's full path, for reading its artifacts.
    path: PathBuf,
}

/// The most recent session names the recent-sessions table always lists.
const RECENT_SESSION_LIMIT: usize = 15;

/// One session's saturating totals over its usable trajectory records.
#[derive(Default)]
struct SessionAggregates {
    /// The sum of every usable record's steps_taken.
    steps: u64,
    /// The sum of execute-script failures, bash failures and rejected control
    /// tool calls over every usable record.
    tool_failures: u64,
    /// The sum of tier-1 compactions and accepted tier-2 summaries over every
    /// usable record.
    compactions: u64,
}

/// One direct child session as the recent-sessions table classifies it.
struct SessionSummary {
    /// The session directory's entry name.
    name: String,
    /// The session directory's full path, for reading its expansion digest.
    path: PathBuf,
    /// The rendered outcome label: a terminal label, absent, or unusable.
    outcome: String,
    /// Whether the session's terminal outcome is anything but complete.
    incomplete: bool,
    /// The session's saturating trajectory aggregates.
    aggregates: SessionAggregates,
}

/// Collect a corpus root's direct child session directories in lexical order.
///
/// A missing corpus root has no child sessions rather than a read error, and
/// any other root read error is returned unchanged so an unreadable corpus is
/// never mistaken for an empty one.
fn collect_child_sessions(dir: &Path) -> io::Result<Vec<ChildSession>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut sessions = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sessions.push(ChildSession {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: entry.path(),
            });
        }
    }
    sessions.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(sessions)
}

/// Classify one direct child session without ever aborting the table.
fn classify_session(session: &Path) -> SessionSummary {
    let name = session
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (outcome, incomplete) = match read_session_metrics(session) {
        SessionMetrics::Usable(metrics) => {
            let incomplete = metrics.terminal_outcome != TerminalOutcome::Complete;
            (terminal_label(&metrics), incomplete)
        }
        SessionMetrics::Absent => ("absent".to_string(), true),
        SessionMetrics::Unusable => ("unusable".to_string(), true),
    };
    SessionSummary {
        name,
        path: session.to_path_buf(),
        outcome,
        incomplete,
        aggregates: aggregate_session_trajectories(session),
    }
}

/// Sum one session's usable trajectory records with saturating addition.
///
/// A missing or unreadable trajectories directory has no usable records, and
/// each malformed or non-regular trajectory file is skipped, so the table
/// still renders partial totals.
fn aggregate_session_trajectories(dir: &Path) -> SessionAggregates {
    let trajectories = dir.join("trajectories");
    let Ok(entries) = fs::read_dir(&trajectories) else {
        return SessionAggregates::default();
    };
    let mut files = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(TRAJECTORY_SUFFIX) {
            files.push((name, entry.path()));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let mut aggregates = SessionAggregates::default();
    for (_, path) in files {
        let Some(record) = read_digest_trajectory(&path) else {
            continue;
        };
        let telemetry = &record.telemetry;
        let tool_failures = telemetry
            .execute_script_failures
            .saturating_add(telemetry.bash_failures)
            .saturating_add(telemetry.rejected_control_tool_calls);
        let compactions = telemetry
            .tier1_compactions
            .saturating_add(telemetry.tier2_summaries_accepted);
        aggregates.steps = aggregates.steps.saturating_add(record.steps_taken);
        aggregates.tool_failures = aggregates.tool_failures.saturating_add(tool_failures);
        aggregates.compactions = aggregates.compactions.saturating_add(compactions);
    }
    aggregates
}

/// Select the union of the fifteen greatest session names and every older
/// incomplete session, as ascending indexes into the lexically sorted input.
fn select_table_sessions(sessions: &[SessionSummary]) -> Vec<usize> {
    let recent_start = sessions.len().saturating_sub(RECENT_SESSION_LIMIT);
    sessions
        .iter()
        .enumerate()
        .filter(|(index, session)| *index >= recent_start || session.incomplete)
        .map(|(index, _)| index)
        .collect()
}

/// The most full session digests one corpus document ever expands.
const MAX_FULL_EXPANSIONS: usize = 2;

/// Select the sessions to expand in full: the greatest-name session always,
/// then the greatest-name incomplete session when it is a different session.
///
/// The input is in ascending lexical name order, so the newest session is last
/// and the newest incomplete session is the last incomplete one. The selection
/// is bounded so a large corpus never expands more than two sessions.
fn select_expansions(sessions: &[SessionSummary]) -> Vec<PathBuf> {
    let mut expansions = Vec::new();
    if let Some(newest) = sessions.last() {
        expansions.push(newest.path.clone());
    }
    if let Some(incomplete) = sessions.iter().rfind(|session| session.incomplete)
        && expansions.last() != Some(&incomplete.path)
    {
        expansions.push(incomplete.path.clone());
    }
    expansions.truncate(MAX_FULL_EXPANSIONS);
    expansions
}

/// Append the recent and incomplete sessions table, or the zero-session note
/// when the corpus holds no direct child directories.
fn render_recent_sessions_table(lines: &mut Vec<String>, sessions: &[SessionSummary]) {
    push_heading(lines, "## Recent & Incomplete Sessions");
    if sessions.is_empty() {
        lines.push("- No sessions found.".to_string());
        return;
    }
    let columns = [
        "Session",
        "Outcome",
        "Steps",
        "Tool Failures",
        "Compactions",
    ];
    lines.push(table_row(&columns));
    let separators = vec!["---"; columns.len()];
    lines.push(table_row(&separators));
    for index in select_table_sessions(sessions) {
        let session = &sessions[index];
        let cells: Vec<String> = vec![
            session.name.clone(),
            session.outcome.clone(),
            session.aggregates.steps.to_string(),
            session.aggregates.tool_failures.to_string(),
            session.aggregates.compactions.to_string(),
        ];
        let cells: Vec<&str> = cells.iter().map(String::as_str).collect();
        lines.push(table_row(&cells));
    }
}

/// Render the corpus report, its recent-sessions section and at most two full
/// session expansions, with exactly one trailing newline.
///
/// The corpus report renders first, so a corpus-root read error is returned
/// before any expansion is attempted. Each expansion is appended verbatim after
/// a blank-line separator, and an expansion's own read error propagates
/// unchanged rather than being skipped.
fn render_corpus_diagnostic_digest(dir: &Path) -> io::Result<String> {
    let report = render_corpus_report(dir)?;
    let sessions = collect_child_sessions(dir)?;
    let summaries: Vec<SessionSummary> = sessions
        .iter()
        .map(|session| classify_session(&session.path))
        .collect();
    let mut lines: Vec<String> = report.lines().map(str::to_string).collect();
    render_recent_sessions_table(&mut lines, &summaries);
    for path in select_expansions(&summaries) {
        lines.push(String::new());
        let expansion = render_session_digest(&path)?;
        lines.extend(expansion.lines().map(str::to_string));
    }
    let mut digest = lines.join("\n");
    digest.push('\n');
    Ok(digest)
}

/// Append the handoff files the session actually carries.
fn push_artifact_inventory(lines: &mut Vec<String>, dir: &Path) {
    push_heading(lines, "## Handoff Artifacts");
    let present: Vec<&str> = HANDOFF_ARTIFACTS
        .into_iter()
        .filter(|name| dir.join(*name).is_file())
        .collect();
    if present.is_empty() {
        lines.push("- None present.".to_string());
        return;
    }
    for name in present {
        lines.push(format!("- {name}"));
    }
}

/// Append the terminal state a usable metrics document supplies, or a noted
/// line when the document is absent or unusable.
fn push_terminal_state(lines: &mut Vec<String>, dir: &Path) {
    push_heading(lines, "## Terminal State");
    match read_session_metrics(dir) {
        SessionMetrics::Usable(metrics) => push_usable_terminal_state(lines, &metrics),
        SessionMetrics::Absent => {
            lines.push("- Terminal state unavailable: metrics.json is absent.".to_string());
        }
        SessionMetrics::Unusable => {
            lines.push("- Terminal state unavailable: metrics.json is unusable.".to_string());
        }
    }
}

/// Append one usable run's terminal outcome, elapsed time and reached passes.
fn push_usable_terminal_state(lines: &mut Vec<String>, metrics: &RunMetrics) {
    lines.push(format!("- Terminal outcome: {}", terminal_label(metrics)));
    lines.push(format!("- Elapsed: {} ms", metrics.elapsed_ms));
    push_pass_state(lines, "Spec", metrics.spec_pass.as_ref());
    push_pass_state(lines, "Tickets", metrics.tickets_pass.as_ref());
    push_triage_state(lines, metrics.triage.as_ref());
    push_review_state(lines, &metrics.review_rounds);
    push_summary_state(lines, metrics.summary.as_ref());
}

/// Append one reached unattended pass's outcome and retry indicators.
fn push_pass_state(lines: &mut Vec<String>, label: &str, pass: Option<&PassMetrics>) {
    let Some(pass) = pass else {
        lines.push(format!("- {label}: not reached"));
        return;
    };
    lines.push(format!(
        "- {label}: {} ({})",
        pass_outcome_label(pass.outcome),
        retry_indicators(pass.retried, pass.succeeded, pass.retry_reason.as_deref())
    ));
}

/// Append the reached triage pass's outcome and retry indicators.
fn push_triage_state(lines: &mut Vec<String>, triage: Option<&TriageMetrics>) {
    let Some(triage) = triage else {
        lines.push("- Triage: not reached".to_string());
        return;
    };
    lines.push(format!(
        "- Triage: {} ({})",
        pass_outcome_label(triage.pass.outcome),
        retry_indicators(
            triage.pass.retried,
            triage.pass.succeeded,
            triage.pass.retry_reason.as_deref()
        )
    ));
}

/// Append every reached review round's outcome and retry indicators.
fn push_review_state(lines: &mut Vec<String>, rounds: &[ReviewRoundMetrics]) {
    if rounds.is_empty() {
        lines.push("- Review: not reached".to_string());
        return;
    }
    for round in rounds {
        lines.push(format!(
            "- Review round {}: {} ({})",
            round.round,
            review_outcome_label(round.outcome),
            retry_indicators(
                round.retried,
                round.succeeded,
                round.retry_reason.as_deref()
            )
        ));
    }
}

/// Append the reached summary pass's stable outcome label.
fn push_summary_state(lines: &mut Vec<String>, summary: Option<&SummaryMetrics>) {
    let Some(summary) = summary else {
        lines.push("- Summary: not reached".to_string());
        return;
    };
    lines.push(format!(
        "- Summary: {}",
        summary_outcome_label(summary.outcome)
    ));
}

/// One embedded fresh-session retry indicator triple.
fn retry_indicators(retried: bool, succeeded: bool, reason: Option<&str>) -> String {
    let reason = reason
        .map(|reason| reason.trim().replace(['\n', '\r'], " "))
        .filter(|reason| !reason.is_empty())
        .unwrap_or_else(|| "none".to_string());
    format!("retried={retried}, succeeded={succeeded}, retry reason={reason}")
}

/// One session's ticket-status document disposition.
enum QueueStatusDisposition {
    /// The session carries no queue-status document.
    Absent,
    /// The present queue-status document cannot be analyzed.
    Unusable,
    /// The present document maps ticket identifiers to status strings.
    Usable(BTreeMap<String, String>),
}

/// Read one session's ticket-status document without aborting the digest.
fn read_queue_status(dir: &Path) -> QueueStatusDisposition {
    let path = dir.join("tickets").join("queue-status.json");
    let presence = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return QueueStatusDisposition::Absent;
        }
        Err(_) => return QueueStatusDisposition::Unusable,
    };
    let metadata = if presence.file_type().is_symlink() {
        match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => return QueueStatusDisposition::Unusable,
        }
    } else {
        presence
    };
    if !metadata.is_file() {
        return QueueStatusDisposition::Unusable;
    }
    let Ok(bytes) = fs::read(&path) else {
        return QueueStatusDisposition::Unusable;
    };
    match serde_json::from_slice::<BTreeMap<String, String>>(&bytes) {
        Ok(statuses) => QueueStatusDisposition::Usable(statuses),
        Err(_) => QueueStatusDisposition::Unusable,
    }
}

/// Append per-status ticket counts and the identifiers carrying each status.
fn push_queue_status(lines: &mut Vec<String>, dir: &Path) {
    push_heading(lines, "## Queue Status");
    match read_queue_status(dir) {
        QueueStatusDisposition::Usable(statuses) => push_queue_counts(lines, statuses),
        QueueStatusDisposition::Absent => {
            lines.push("- Queue status: absent (tickets/queue-status.json).".to_string());
        }
        QueueStatusDisposition::Unusable => {
            lines.push("- Queue status: unusable (tickets/queue-status.json).".to_string());
        }
    }
}

/// Append one sorted count line per observed status and its sorted ticket ids.
fn push_queue_counts(lines: &mut Vec<String>, statuses: BTreeMap<String, String>) {
    if statuses.is_empty() {
        lines.push("- Queue status: empty.".to_string());
        return;
    }
    let mut by_status: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (ticket, status) in statuses {
        by_status.entry(status).or_default().push(ticket);
    }
    for (status, mut tickets) in by_status {
        tickets.sort();
        lines.push(format!(
            "- {status} ({}): {}",
            tickets.len(),
            tickets.join(", ")
        ));
    }
}

/// The directory, under a session, that every spilled command log occupies.
const SPILL_LOG_DIRECTORY: &str = "tools-output";

/// The exact header prefix every save_spill log begins with.
const SPILL_COMMAND_PREFIX: &[u8] = b"Command:\n";

/// The exact separator between a spill log's command and its output.
const SPILL_OUTPUT_SEPARATOR: &[u8] = b"\n\nOutput:\n";

/// The originating command a save_spill-formatted log carries, or None when
/// the exact header prefix and output separator are not both present.
fn spill_command(bytes: &[u8]) -> Option<String> {
    let rest = bytes.strip_prefix(SPILL_COMMAND_PREFIX)?;
    let end = rest
        .windows(SPILL_OUTPUT_SEPARATOR.len())
        .position(|window| window == SPILL_OUTPUT_SEPARATOR)?;
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

/// Append every regular spill log in lexical filename order with its exact
/// byte size and originating command, or a noted placeholder when the session
/// has no spill directory or no regular spill files.
fn push_spill_inventory(lines: &mut Vec<String>, dir: &Path) {
    push_heading(lines, "## Spill Inventory");
    let entries = scan_spill_inventory(dir);
    if entries.is_empty() {
        lines.push("- None recorded.".to_string());
        return;
    }
    lines.extend(entries);
}

/// Read the regular files directly under a session's tools-output directory,
/// in plain lexical filename order, skipping non-regular entries.
fn scan_spill_inventory(dir: &Path) -> Vec<String> {
    let directory = dir.join(SPILL_LOG_DIRECTORY);
    let Ok(entries) = fs::read_dir(&directory) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        files.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
            metadata.len(),
        ));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
        .into_iter()
        .map(|(name, path, size)| spill_inventory_line(&name, size, &path))
        .collect()
}

/// Render one spill inventory entry, adding the originating command only when
/// the log carries a well-formed save_spill header.
fn spill_inventory_line(name: &str, size: u64, path: &Path) -> String {
    let command = fs::read(path).ok().and_then(|bytes| spill_command(&bytes));
    match command {
        Some(command) => format!("- {name} ({size} bytes): {command}"),
        None => format!("- {name} ({size} bytes)"),
    }
}

/// The trajectory table's columns, in fixed order.
const TRAJECTORY_COLUMNS: [&str; 17] = [
    "file",
    "phase",
    "role",
    "model",
    "ticket_id",
    "attempt",
    "steps_taken",
    "exit_status",
    "execute_script_failures",
    "bash_failures",
    "bash_output_spills",
    "rejected_control_tool_calls",
    "truncation_recoveries",
    "repeated_tool_warnings",
    "tier1_compactions",
    "tier2_summaries_accepted",
    "tier2_summary_failures",
];

/// The longest one extracted tool-error sample may be, in UTF-8 bytes.
const ERROR_SAMPLE_MAX_BYTES: usize = 200;

/// The most deduplicated tool-error samples one digest renders.
const ERROR_SAMPLE_LIMIT: usize = 20;

/// One trajectory file's digest-visible fields. Every field defaults, so a
/// trajectory written before a field existed still decodes and unknown fields
/// are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DigestTrajectoryRecord {
    phase: String,
    role: String,
    model: String,
    ticket_id: Option<String>,
    attempt: Option<u32>,
    steps_taken: u64,
    exit_status: String,
    messages: Vec<crate::api::Message>,
    telemetry: crate::loops::LoopTelemetry,
}

/// One session's trajectories as the digest renders them.
#[derive(Default)]
struct DigestTrajectories {
    /// One rendered table row per usable trajectory, in lexical file order.
    rows: Vec<String>,
    /// The deduplicated tool-error samples, in first-occurrence order.
    samples: Vec<String>,
    /// How many unreadable or malformed trajectory files were counted once.
    skipped: u64,
}

/// Append the trajectory table, its skipped-file count and a noted placeholder
/// when the session carries no usable trajectory.
fn push_trajectories(lines: &mut Vec<String>, trajectories: &DigestTrajectories) {
    push_heading(lines, "## Trajectories");
    if trajectories.rows.is_empty() {
        lines.push("- None recorded.".to_string());
    } else {
        lines.push(table_row(&TRAJECTORY_COLUMNS));
        let separators = vec!["---"; TRAJECTORY_COLUMNS.len()];
        lines.push(table_row(&separators));
        lines.extend(trajectories.rows.iter().cloned());
    }
    if trajectories.skipped > 0 {
        lines.push(format!(
            "- Skipped unusable trajectory files: {}.",
            trajectories.skipped
        ));
    }
}

/// Read every <dir>/trajectories/*.traj.json file in plain lexical filename
/// order, rendering one row per usable record and counting each unusable file
/// once without aborting the table.
fn scan_digest_trajectories(dir: &Path) -> DigestTrajectories {
    let trajectories = dir.join("trajectories");
    let Ok(entries) = fs::read_dir(&trajectories) else {
        return DigestTrajectories::default();
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn_unusable(&trajectories, &error.to_string());
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(TRAJECTORY_SUFFIX) {
            files.push((name, entry.path()));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let mut digest = DigestTrajectories::default();
    for (name, path) in files {
        match read_digest_trajectory(&path) {
            Some(record) => {
                digest.rows.push(trajectory_row(&name, &record));
                fold_error_samples(&mut digest.samples, &record);
            }
            None => digest.skipped = digest.skipped.saturating_add(1),
        }
    }
    digest
}

/// Fold every Tool-role message that reports an error into the bounded,
/// deduplicated sample list, preserving first-occurrence order.
fn fold_error_samples(samples: &mut Vec<String>, record: &DigestTrajectoryRecord) {
    for message in &record.messages {
        if samples.len() >= ERROR_SAMPLE_LIMIT {
            return;
        }
        let Some(sample) = tool_error_sample(message) else {
            continue;
        };
        if !samples.contains(&sample) {
            samples.push(sample);
        }
    }
}

/// The one single-line error sample a message contributes, or None when the
/// message is not a Tool-role report that starts with [ERROR or Error:.
fn tool_error_sample(message: &crate::api::Message) -> Option<String> {
    if message.role != crate::api::Role::Tool {
        return None;
    }
    let content = message.content.as_deref()?.trim();
    let line = content.lines().next()?.trim();
    if !(line.starts_with("[ERROR") || line.starts_with("Error:")) {
        return None;
    }
    Some(truncate_error_sample(line))
}

/// The longest prefix of a sample of at most the byte cap, cut on a UTF-8
/// character boundary so multi-byte text is never split.
fn truncate_error_sample(line: &str) -> String {
    if line.len() <= ERROR_SAMPLE_MAX_BYTES {
        return line.to_string();
    }
    let mut end = ERROR_SAMPLE_MAX_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_string()
}

/// Append the deduplicated tool-error samples, or a noted placeholder when the
/// session recorded none.
fn push_error_samples(lines: &mut Vec<String>, samples: &[String]) {
    push_heading(lines, "## Error Samples");
    if samples.is_empty() {
        lines.push("- None recorded.".to_string());
        return;
    }
    for sample in samples {
        lines.push(format!("- {sample}"));
    }
}

/// Read one trajectory document the digest can render, or note the file
/// unusable and return None so the surrounding table still renders.
fn read_digest_trajectory(path: &Path) -> Option<DigestTrajectoryRecord> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            warn_unusable(path, "not a regular file");
            return None;
        }
        Err(error) => {
            warn_unusable(path, &error.to_string());
            return None;
        }
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            warn_unusable(path, &error.to_string());
            return None;
        }
    };
    match serde_json::from_slice::<DigestTrajectoryRecord>(&bytes) {
        Ok(record) => Some(record),
        Err(error) => {
            warn_unusable(path, &error.to_string());
            None
        }
    }
}

/// Render one table row for a usable trajectory: its identity, outcome and the
/// nine telemetry counters that explain the run's friction.
fn trajectory_row(name: &str, record: &DigestTrajectoryRecord) -> String {
    let telemetry = &record.telemetry;
    let cells: Vec<String> = vec![
        name.to_string(),
        record.phase.clone(),
        record.role.clone(),
        record.model.clone(),
        record.ticket_id.clone().unwrap_or_default(),
        record
            .attempt
            .map(|attempt| attempt.to_string())
            .unwrap_or_default(),
        record.steps_taken.to_string(),
        record.exit_status.clone(),
        telemetry.execute_script_failures.to_string(),
        telemetry.bash_failures.to_string(),
        telemetry.bash_output_spills.to_string(),
        telemetry.rejected_control_tool_calls.to_string(),
        telemetry.truncation_recoveries.to_string(),
        telemetry.repeated_tool_warnings.to_string(),
        telemetry.tier1_compactions.to_string(),
        telemetry.tier2_summaries_accepted.to_string(),
        telemetry.tier2_summary_failures.to_string(),
    ];
    let cells: Vec<&str> = cells.iter().map(String::as_str).collect();
    table_row(&cells)
}

/// One Markdown table row holding exactly these cells.
fn table_row(cells: &[&str]) -> String {
    format!("| {} |", cells.join(" | "))
}

/// One mode's analyzed-run totals.
#[derive(Default)]
struct ModeAccumulator {
    runs: u64,
    completed: u64,
}

/// One provider role's corpus-wide counters, tokens and priced total.
#[derive(Default)]
struct RoleAccumulator {
    invocations: u64,
    steps: u64,
    http_requests: u64,
    http_retries: u64,
    usage: TokenUsage,
    estimated_cost_usd: f64,
    priced: bool,
}

/// One phase's fresh-session retry attempts and their successful outcomes.
#[derive(Default)]
struct FreshRetryAccumulator {
    reached: u64,
    retried: u64,
    succeeded: u64,
    succeeded_after_retry: u64,
}

impl FreshRetryAccumulator {
    /// Fold one reached pass's retry and final success outcome.
    fn add_pass(&mut self, retried: bool, succeeded: bool) {
        self.reached = self.reached.saturating_add(1);
        if retried {
            self.retried = self.retried.saturating_add(1);
            if succeeded {
                self.succeeded_after_retry = self.succeeded_after_retry.saturating_add(1);
            }
        }
        if succeeded {
            self.succeeded = self.succeeded.saturating_add(1);
        }
    }
}

/// Corpus-wide queue loop and tool-friction totals.
#[derive(Default)]
struct LoopFrictionAccumulator {
    elapsed_ms: u64,
    bash_calls: u64,
    bash_failures: u64,
    bash_timeouts: u64,
    bash_output_spills: u64,
    script_calls: u64,
    script_failures: u64,
    script_timeouts: u64,
    rejected_control_calls: u64,
    rejected_tool_calls: u64,
    tier1_compactions: u64,
    tier2_summaries: u64,
    tier2_summary_failures: u64,
    overflow_recoveries: u64,
    truncation_recoveries: u64,
    repeated_turn_warnings: u64,
    repeated_turn_aborts: u64,
}

impl LoopFrictionAccumulator {
    /// Fold one ticket's loop telemetry into the corpus totals, saturating
    /// every counter.
    fn add(&mut self, telemetry: &crate::loops::LoopTelemetry) {
        self.elapsed_ms = self.elapsed_ms.saturating_add(telemetry.elapsed_ms);
        self.bash_calls = self.bash_calls.saturating_add(telemetry.bash_calls);
        self.bash_failures = self.bash_failures.saturating_add(telemetry.bash_failures);
        self.bash_timeouts = self.bash_timeouts.saturating_add(telemetry.bash_timeouts);
        self.bash_output_spills = self
            .bash_output_spills
            .saturating_add(telemetry.bash_output_spills);
        self.script_calls = self
            .script_calls
            .saturating_add(telemetry.execute_script_calls);
        self.script_failures = self
            .script_failures
            .saturating_add(telemetry.execute_script_failures);
        self.script_timeouts = self
            .script_timeouts
            .saturating_add(telemetry.execute_script_timeouts);
        self.rejected_control_calls = self
            .rejected_control_calls
            .saturating_add(telemetry.rejected_control_tool_calls);
        self.rejected_tool_calls = self
            .rejected_tool_calls
            .saturating_add(telemetry.rejected_other_tool_calls);
        self.tier1_compactions = self
            .tier1_compactions
            .saturating_add(telemetry.tier1_compactions);
        self.tier2_summaries = self
            .tier2_summaries
            .saturating_add(telemetry.tier2_summaries_accepted);
        self.tier2_summary_failures = self
            .tier2_summary_failures
            .saturating_add(telemetry.tier2_summary_failures);
        self.overflow_recoveries = self
            .overflow_recoveries
            .saturating_add(telemetry.overflow_compaction_recoveries);
        self.truncation_recoveries = self
            .truncation_recoveries
            .saturating_add(telemetry.truncation_recoveries);
        self.repeated_turn_warnings = self
            .repeated_turn_warnings
            .saturating_add(telemetry.repeated_tool_warnings);
        self.repeated_turn_aborts = self
            .repeated_turn_aborts
            .saturating_add(telemetry.repeated_tool_aborts);
    }
}

/// The private corpus aggregation state. Only the rendered Markdown leaves
/// this module, so every accumulator stays an implementation detail.
#[derive(Default)]
struct CorpusAccumulator {
    analyzed_runs: u64,
    skipped_files: usize,
    modes: BTreeMap<String, ModeAccumulator>,
    elapsed_total_ms: u64,
    completed_runs: u64,
    completed_elapsed_ms: u64,
    priced_runs: u64,
    estimated_cost_usd: f64,
    priced_completed_tickets: u64,
    terminal_outcomes: BTreeMap<String, u64>,
    provider_roles: BTreeMap<String, RoleAccumulator>,
    ticket_records: u64,
    attempts: u64,
    first_pass_completions: u64,
    retried_tickets: u64,
    rescued_tickets: u64,
    first_attempt_failures: u64,
    first_attempt_failure_categories: BTreeMap<String, u64>,
    escalations: u64,
    rescued_escalations: u64,
    triage_runs: u64,
    triage_succeeded: u64,
    triage_retried: u64,
    triage_outcomes: BTreeMap<String, u64>,
    drafts: u64,
    ready: u64,
    done: u64,
    blocked: u64,
    queue_authorized: u64,
    queue_unauthorized: u64,
    spec_retries: FreshRetryAccumulator,
    tickets_retries: FreshRetryAccumulator,
    triage_retries: FreshRetryAccumulator,
    review_retries: BTreeMap<u64, FreshRetryAccumulator>,
    gate_runs: u64,
    gate_failures: u64,
    gate_elapsed_ms: u64,
    review_rounds: u64,
    review_stalls: u64,
    review_outcomes: BTreeMap<String, u64>,
    summary_runs: u64,
    summary_accepted: u64,
    summary_pass_at_1: u64,
    summary_with_candidates: u64,
    summary_outcomes: BTreeMap<String, u64>,
    rejection_categories: BTreeMap<String, u64>,
    friction: LoopFrictionAccumulator,
    dirty_continued: u64,
    dirty_stashed_restored: u64,
    dirty_stashed_left: u64,
}

impl CorpusAccumulator {
    /// Fold one analyzed version-2 run into every corpus dimension with
    /// saturating integer addition.
    fn add(&mut self, metrics: &RunMetrics) {
        self.analyzed_runs = self.analyzed_runs.saturating_add(1);
        self.elapsed_total_ms = self.elapsed_total_ms.saturating_add(metrics.elapsed_ms);
        let completed = metrics.terminal_outcome == TerminalOutcome::Complete;
        if completed {
            self.completed_runs = self.completed_runs.saturating_add(1);
            self.completed_elapsed_ms =
                self.completed_elapsed_ms.saturating_add(metrics.elapsed_ms);
        }
        let mode = self.modes.entry(metrics.mode.clone()).or_default();
        mode.runs = mode.runs.saturating_add(1);
        if completed {
            mode.completed = mode.completed.saturating_add(1);
        }
        bump(&mut self.terminal_outcomes, terminal_label(metrics));
        match metrics.dirty_handling {
            Some(DirtyHandling::Continued) => {
                self.dirty_continued = self.dirty_continued.saturating_add(1);
            }
            Some(DirtyHandling::StashedRestored) => {
                self.dirty_stashed_restored = self.dirty_stashed_restored.saturating_add(1);
            }
            Some(DirtyHandling::StashedLeft) => {
                self.dirty_stashed_left = self.dirty_stashed_left.saturating_add(1);
            }
            None => {}
        }
        if let Some(cost) = metrics.estimated_cost_usd {
            self.priced_runs = self.priced_runs.saturating_add(1);
            self.estimated_cost_usd += cost;
            let completed_tickets = u64::try_from(
                metrics
                    .queue_rounds
                    .iter()
                    .flat_map(|round| round.metrics.tickets.iter())
                    .filter(|ticket| ticket.final_status == TicketStatusTag::Completed)
                    .count(),
            )
            .unwrap_or(u64::MAX);
            self.priced_completed_tickets = self
                .priced_completed_tickets
                .saturating_add(completed_tickets);
        }
        for role in &metrics.provider_roles {
            self.add_role(role);
        }
        self.add_queue(metrics);
        self.add_triage(metrics);
        self.add_fresh_retries(metrics);
        self.add_transition_gate(metrics);
        self.add_review(metrics);
        self.add_summary(metrics);
    }

    /// Fold one provider role's counters, tokens and priced estimate.
    fn add_role(&mut self, role: &ProviderRoleMetrics) {
        let entry = self.provider_roles.entry(role.role.clone()).or_default();
        entry.invocations = entry.invocations.saturating_add(role.invocations);
        entry.steps = entry.steps.saturating_add(role.steps);
        entry.http_requests = entry.http_requests.saturating_add(role.http_requests);
        entry.http_retries = entry.http_retries.saturating_add(role.http_retries);
        entry.usage = entry.usage.saturating_add(role.usage);
        if let Some(cost) = role.estimated_cost_usd {
            entry.estimated_cost_usd += cost;
            entry.priced = true;
        }
    }

    /// Fold every ticket record of every queue round into the funnel and loop
    /// friction totals.
    fn add_queue(&mut self, metrics: &RunMetrics) {
        for round in &metrics.queue_rounds {
            for ticket in &round.metrics.tickets {
                self.ticket_records = self.ticket_records.saturating_add(1);
                self.attempts = self.attempts.saturating_add(ticket.attempt_count);
                let completed = ticket.final_status == TicketStatusTag::Completed;
                if completed && ticket.attempt_count == 1 {
                    self.first_pass_completions = self.first_pass_completions.saturating_add(1);
                }
                if ticket.attempt_count > 1 {
                    self.retried_tickets = self.retried_tickets.saturating_add(1);
                    if completed && ticket.attempt_count == 2 {
                        self.rescued_tickets = self.rescued_tickets.saturating_add(1);
                    }
                }
                let failed_first_attempt = ticket.attempt_count > 0
                    && (ticket.attempt_count > 1
                        || ticket.first_attempt_outcome != Some(AttemptOutcomeTag::Complete));
                if failed_first_attempt {
                    self.first_attempt_failures = self.first_attempt_failures.saturating_add(1);
                    let category = ticket
                        .first_attempt_outcome
                        .map(attempt_outcome_label)
                        .unwrap_or("unknown");
                    bump(
                        &mut self.first_attempt_failure_categories,
                        category.to_string(),
                    );
                }
                if ticket.retry_escalated {
                    self.escalations = self.escalations.saturating_add(1);
                    if completed {
                        self.rescued_escalations = self.rescued_escalations.saturating_add(1);
                    }
                }
                self.friction.add(&ticket.telemetry);
            }
        }
    }

    /// Fold the triage pass's outcomes and report-derived counts.
    fn add_triage(&mut self, metrics: &RunMetrics) {
        let Some(triage) = &metrics.triage else {
            return;
        };
        self.triage_runs = self.triage_runs.saturating_add(1);
        if triage.pass.succeeded {
            self.triage_succeeded = self.triage_succeeded.saturating_add(1);
        }
        if triage.pass.retried {
            self.triage_retried = self.triage_retried.saturating_add(1);
        }
        bump(
            &mut self.triage_outcomes,
            pass_outcome_label(triage.pass.outcome).to_string(),
        );
        self.drafts = self.drafts.saturating_add(triage.draft_count.unwrap_or(0));
        self.ready = self.ready.saturating_add(triage.ready_count.unwrap_or(0));
        self.done = self.done.saturating_add(triage.done_count.unwrap_or(0));
        self.blocked = self
            .blocked
            .saturating_add(triage.blocked_count.unwrap_or(0));
        match triage.queue_authorized {
            Some(true) => self.queue_authorized = self.queue_authorized.saturating_add(1),
            Some(false) => {
                self.queue_unauthorized = self.queue_unauthorized.saturating_add(1);
            }
            None => {}
        }
    }

    /// Fold each reached phase's fresh-session retry outcome.
    fn add_fresh_retries(&mut self, metrics: &RunMetrics) {
        if let Some(pass) = &metrics.spec_pass {
            self.spec_retries.add_pass(pass.retried, pass.succeeded);
        }
        if let Some(pass) = &metrics.tickets_pass {
            self.tickets_retries.add_pass(pass.retried, pass.succeeded);
        }
        if let Some(triage) = &metrics.triage {
            self.triage_retries
                .add_pass(triage.pass.retried, triage.pass.succeeded);
        }
        for round in &metrics.review_rounds {
            self.review_retries
                .entry(round.round)
                .or_default()
                .add_pass(round.retried, round.succeeded);
        }
    }

    /// Fold the transition-gate aggregate.
    fn add_transition_gate(&mut self, metrics: &RunMetrics) {
        self.gate_runs = self.gate_runs.saturating_add(metrics.transition_gate.runs);
        self.gate_failures = self
            .gate_failures
            .saturating_add(metrics.transition_gate.failures);
        self.gate_elapsed_ms = self
            .gate_elapsed_ms
            .saturating_add(metrics.transition_gate.elapsed_ms);
    }

    /// Fold every review round's convergence outcome.
    fn add_review(&mut self, metrics: &RunMetrics) {
        let rounds = u64::try_from(metrics.review_rounds.len()).unwrap_or(u64::MAX);
        self.review_rounds = self.review_rounds.saturating_add(rounds);
        for round in &metrics.review_rounds {
            if matches!(
                round.outcome,
                ReviewRoundOutcome::CircuitBroken | ReviewRoundOutcome::RoundCapReached
            ) {
                self.review_stalls = self.review_stalls.saturating_add(1);
            }
            bump(
                &mut self.review_outcomes,
                review_outcome_label(round.outcome).to_string(),
            );
        }
    }

    /// Fold the summary pass's outcome and rejected-candidate categories.
    fn add_summary(&mut self, metrics: &RunMetrics) {
        let Some(summary) = &metrics.summary else {
            return;
        };
        self.summary_runs = self.summary_runs.saturating_add(1);
        if summary.accepted {
            self.summary_accepted = self.summary_accepted.saturating_add(1);
        }
        if summary.candidates_generated > 0 {
            self.summary_with_candidates = self.summary_with_candidates.saturating_add(1);
        }
        if summary.accepted && summary.candidates_generated == 1 {
            self.summary_pass_at_1 = self.summary_pass_at_1.saturating_add(1);
        }
        bump(
            &mut self.summary_outcomes,
            summary_outcome_label(summary.outcome).to_string(),
        );
        for category in &summary.rejected_candidates {
            bump(
                &mut self.rejection_categories,
                rejection_label(*category).to_string(),
            );
        }
    }

    /// Render the complete scorecard with fixed section order and exactly one
    /// final newline.
    fn render(&self) -> String {
        let mut lines = Vec::new();
        lines.push(format!(
            "{} runs analyzed, {} metrics files skipped",
            self.analyzed_runs, self.skipped_files
        ));
        lines.push(String::new());
        lines.push("# ejaj Execution Metrics".to_string());
        self.render_modes(&mut lines);
        self.render_elapsed_and_cost(&mut lines);
        self.render_terminal_outcomes(&mut lines);
        self.render_provider_roles(&mut lines);
        self.render_queue_funnel(&mut lines);
        self.render_triage(&mut lines);
        self.render_transition_gate(&mut lines);
        self.render_review_and_summary(&mut lines);
        self.render_friction(&mut lines);
        self.render_dirty_handling(&mut lines);
        let mut report = lines.join("\n");
        report.push('\n');
        report
    }

    /// Render per-mode run totals and completion rates in lexical mode order.
    fn render_modes(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Mode Summary");
        lines.push("| Mode | Runs | Completed | Completion Rate |".to_string());
        lines.push("| --- | --- | --- | --- |".to_string());
        for (mode, stats) in &self.modes {
            lines.push(format!(
                "| {mode} | {} | {} | {} |",
                stats.runs,
                stats.completed,
                completion_rate(stats.completed, stats.runs)
            ));
        }
    }

    /// Render elapsed totals, means and priced-run cost figures.
    fn render_elapsed_and_cost(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Elapsed & Cost");
        lines.push(format!("- Total elapsed: {} ms", self.elapsed_total_ms));
        lines.push(format!(
            "- Mean elapsed per analyzed run: {}",
            mean_ms(self.elapsed_total_ms, self.analyzed_runs)
        ));
        lines.push(format!(
            "- Mean elapsed per completed run: {}",
            mean_ms(self.completed_elapsed_ms, self.completed_runs)
        ));
        lines.push(format!("- Priced runs: {}", self.priced_runs));
        lines.push(format!(
            "- Estimated cost: {}",
            cost_total(self.estimated_cost_usd, self.priced_runs > 0)
        ));
        lines.push(format!(
            "- Mean cost per completed ticket: {}",
            mean_cost(self.estimated_cost_usd, self.priced_completed_tickets)
        ));
    }

    /// Render terminal-outcome labels in lexical order.
    fn render_terminal_outcomes(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Terminal Outcomes");
        lines.push("| Outcome | Runs |".to_string());
        lines.push("| --- | --- |".to_string());
        for (outcome, runs) in &self.terminal_outcomes {
            lines.push(format!("| {outcome} | {runs} |"));
        }
    }

    /// Render provider-role counters, tokens, cache hit rates and cost totals
    /// in lexical role order.
    fn render_provider_roles(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Provider Roles");
        lines.push(
            "| Role | Invocations | Steps | HTTP Requests | HTTP Retries | Input Tokens | Cached Input Tokens | Output Tokens | Reasoning Tokens | Cache Hit Rate | Estimated Cost |"
                .to_string(),
        );
        lines.push(
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |".to_string(),
        );
        for (role, stats) in &self.provider_roles {
            lines.push(format!(
                "| {role} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                stats.invocations,
                stats.steps,
                stats.http_requests,
                stats.http_retries,
                stats.usage.input_tokens,
                stats.usage.cached_input_tokens,
                stats.usage.output_tokens,
                stats.usage.reasoning_tokens,
                cache_hit_rate(&stats.usage),
                cost_total(stats.estimated_cost_usd, stats.priced)
            ));
        }
    }

    /// Render the queue ticket, attempt, rescue, failure and escalation funnel.
    fn render_queue_funnel(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Queue Funnel");
        for line in [
            format!("- Ticket records: {}", self.ticket_records),
            format!("- Attempts: {}", self.attempts),
            format!("- First-pass completions: {}", self.first_pass_completions),
            format!("- Retried tickets: {}", self.retried_tickets),
            format!("- Rescued tickets: {}", self.rescued_tickets),
            format!("- First-attempt failures: {}", self.first_attempt_failures),
            format!("- Escalations: {}", self.escalations),
            format!("- Rescued escalations: {}", self.rescued_escalations),
        ] {
            lines.push(line);
        }
        lines.push(String::new());
        lines.push("| First Attempt Outcome | Failures |".to_string());
        lines.push("| --- | --- |".to_string());
        for (outcome, failures) in &self.first_attempt_failure_categories {
            lines.push(format!("| {outcome} | {failures} |"));
        }
    }

    /// Render the triage outcomes and fresh-session retry outcomes.
    fn render_triage(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Triage & Fresh-Session Retries");
        for line in [
            format!("- Triage runs: {}", self.triage_runs),
            format!("- Triage succeeded: {}", self.triage_succeeded),
            format!("- Triage retried: {}", self.triage_retried),
            format!("- Drafts: {}", self.drafts),
            format!("- Ready: {}", self.ready),
            format!("- Done: {}", self.done),
            format!("- Blocked: {}", self.blocked),
            format!("- Queue authorized: {}", self.queue_authorized),
            format!("- Queue unauthorized: {}", self.queue_unauthorized),
        ] {
            lines.push(line);
        }
        lines.push(String::new());
        lines.push("| Triage Outcome | Runs |".to_string());
        lines.push("| --- | --- |".to_string());
        for (outcome, runs) in &self.triage_outcomes {
            lines.push(format!("| {outcome} | {runs} |"));
        }
        lines.push(String::new());
        lines.push("| Phase | Reached | Retried | Succeeded | Succeeded After Retry |".to_string());
        lines.push("| --- | --- | --- | --- | --- |".to_string());
        for (phase, stats) in [
            ("spec", &self.spec_retries),
            ("tickets", &self.tickets_retries),
            ("triage", &self.triage_retries),
        ] {
            lines.push(fresh_retry_row(phase, stats));
        }
        for (round, stats) in &self.review_retries {
            lines.push(fresh_retry_row(&format!("review {round}"), stats));
        }
    }

    /// Render the transition-gate run, failure and elapsed totals.
    fn render_transition_gate(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Transition Gate");
        for line in [
            format!("- Gate runs: {}", self.gate_runs),
            format!("- Gate failures: {}", self.gate_failures),
            format!("- Gate elapsed: {} ms", self.gate_elapsed_ms),
        ] {
            lines.push(line);
        }
    }

    /// Render review convergence and stall outcomes plus summary outcomes and
    /// rejection categories.
    fn render_review_and_summary(&self, lines: &mut Vec<String>) {
        push_heading(lines, "## Review & Summary");
        lines.push(format!("- Review rounds: {}", self.review_rounds));
        lines.push(format!("- Review stalls: {}", self.review_stalls));
        lines.push(String::new());
        lines.push("| Review Outcome | Rounds |".to_string());
        lines.push("| --- | --- |".to_string());
        for (outcome, rounds) in &self.review_outcomes {
            lines.push(format!("| {outcome} | {rounds} |"));
        }
        lines.push(format!("- Summary runs: {}", self.summary_runs));
        lines.push(format!("- Summaries accepted: {}", self.summary_accepted));
        lines.push(format!(
            "- Summary pass@1: {}/{} ({})",
            self.summary_pass_at_1,
            self.summary_with_candidates,
            completion_rate(self.summary_pass_at_1, self.summary_with_candidates)
        ));
        lines.push(String::new());
        lines.push("| Summary Outcome | Runs |".to_string());
        lines.push("| --- | --- |".to_string());
        for (outcome, runs) in &self.summary_outcomes {
            lines.push(format!("| {outcome} | {runs} |"));
        }
        lines.push(String::new());
        lines.push("| Summary Rejection | Candidates |".to_string());
        lines.push("| --- | --- |".to_string());
        for (category, candidates) in &self.rejection_categories {
            lines.push(format!("| {category} | {candidates} |"));
        }
    }

    /// Render dirty-handling counts only when at least one analyzed run
    /// carries the field, so a corpus with no such run renders unchanged.
    fn render_dirty_handling(&self, lines: &mut Vec<String>) {
        if self.dirty_continued == 0
            && self.dirty_stashed_restored == 0
            && self.dirty_stashed_left == 0
        {
            return;
        }
        push_heading(lines, "## Dirty Handling");
        lines.push("| Handling | Runs |".to_string());
        lines.push("| --- | --- |".to_string());
        lines.push(format!("| continued | {} |", self.dirty_continued));
        lines.push(format!(
            "| stashed-restored | {} |",
            self.dirty_stashed_restored
        ));
        lines.push(format!("| stashed-left | {} |", self.dirty_stashed_left));
    }

    /// Render the queue loop and tool-friction totals.
    fn render_friction(&self, lines: &mut Vec<String>) {
        let friction = &self.friction;
        push_heading(lines, "## Queue Loop & Tool Friction");
        for line in [
            format!("- Bash calls: {}", friction.bash_calls),
            format!("- Bash failures: {}", friction.bash_failures),
            format!("- Bash timeouts: {}", friction.bash_timeouts),
            format!("- Bash output spills: {}", friction.bash_output_spills),
            format!("- Script calls: {}", friction.script_calls),
            format!("- Script failures: {}", friction.script_failures),
            format!("- Script timeouts: {}", friction.script_timeouts),
            format!(
                "- Rejected control calls: {}",
                friction.rejected_control_calls
            ),
            format!("- Rejected tool calls: {}", friction.rejected_tool_calls),
            format!("- Tier 1 compactions: {}", friction.tier1_compactions),
            format!("- Tier 2 summaries: {}", friction.tier2_summaries),
            format!(
                "- Tier 2 summary failures: {}",
                friction.tier2_summary_failures
            ),
            format!("- Overflow recoveries: {}", friction.overflow_recoveries),
            format!(
                "- Truncation recoveries: {}",
                friction.truncation_recoveries
            ),
            format!(
                "- Repeated-turn warnings: {}",
                friction.repeated_turn_warnings
            ),
            format!("- Repeated-turn aborts: {}", friction.repeated_turn_aborts),
            format!("- Loop elapsed: {} ms", friction.elapsed_ms),
        ] {
            lines.push(line);
        }
    }
}

/// Append one blank-separated level-two heading.
fn push_heading(lines: &mut Vec<String>, heading: &str) {
    lines.push(String::new());
    lines.push(heading.to_string());
    lines.push(String::new());
}

/// One fresh-session table row in the declared column order.
fn fresh_retry_row(phase: &str, stats: &FreshRetryAccumulator) -> String {
    format!(
        "| {phase} | {} | {} | {} | {} |",
        stats.reached, stats.retried, stats.succeeded, stats.succeeded_after_retry
    )
}

/// Saturating increment of one map-backed counter.
fn bump(map: &mut BTreeMap<String, u64>, key: String) {
    let slot = map.entry(key).or_insert(0);
    *slot = slot.saturating_add(1);
}

/// The stable terminal-outcome label, including the explanatory detail when
/// the run carries one.
fn terminal_label(metrics: &RunMetrics) -> String {
    let (base, fallback) = match metrics.terminal_outcome {
        TerminalOutcome::Complete => return "complete".to_string(),
        TerminalOutcome::Retry => ("retry", "unspecified"),
        TerminalOutcome::WriteFailed => ("write_failed", "unspecified"),
        TerminalOutcome::SummaryFailed => ("summary_failed", "summary"),
        TerminalOutcome::GitFailed => ("git_failed", "unspecified"),
    };
    let detail = metrics
        .terminal_detail
        .as_deref()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .map(|detail| detail.replace(['\n', '\r'], " ").replace('|', "/"));
    format!("{base}: {}", detail.as_deref().unwrap_or(fallback))
}

/// One attempt outcome's stable wire label.
fn attempt_outcome_label(outcome: AttemptOutcomeTag) -> &'static str {
    match outcome {
        AttemptOutcomeTag::Complete => "complete",
        AttemptOutcomeTag::TurnEnd => "turn_end",
        AttemptOutcomeTag::FailedApi => "failed_api",
        AttemptOutcomeTag::FailedTransport => "failed_transport",
        AttemptOutcomeTag::FailedMalformed => "failed_malformed",
        AttemptOutcomeTag::FailedStepLimit => "failed_step_limit",
        AttemptOutcomeTag::FailedContextGuard => "failed_context_guard",
    }
}

/// One triage pass outcome's stable wire label.
fn pass_outcome_label(outcome: PassOutcome) -> &'static str {
    match outcome {
        PassOutcome::Handoff => "handoff",
        PassOutcome::TurnEnd => "turn_end",
        PassOutcome::FailedApi => "failed_api",
        PassOutcome::FailedTransport => "failed_transport",
        PassOutcome::FailedMalformed => "failed_malformed",
        PassOutcome::FailedStepLimit => "failed_step_limit",
        PassOutcome::FailedContextGuard => "failed_context_guard",
    }
}

/// One review round's stable outcome label.
fn review_outcome_label(outcome: ReviewRoundOutcome) -> &'static str {
    match outcome {
        ReviewRoundOutcome::Passed => "passed",
        ReviewRoundOutcome::FixesQueued => "fixes_queued",
        ReviewRoundOutcome::TurnEnd => "turn_end",
        ReviewRoundOutcome::Failed => "failed",
        ReviewRoundOutcome::CircuitBroken => "circuit_broken",
        ReviewRoundOutcome::RoundCapReached => "round_cap_reached",
    }
}

/// One summary pass's stable outcome label.
fn summary_outcome_label(outcome: SummaryOutcome) -> &'static str {
    match outcome {
        SummaryOutcome::Accepted => "accepted",
        SummaryOutcome::Invalid => "invalid",
        SummaryOutcome::FailedApi => "failed_api",
        SummaryOutcome::FailedTransport => "failed_transport",
        SummaryOutcome::FailedMalformed => "failed_malformed",
        SummaryOutcome::FailedStepLimit => "failed_step_limit",
        SummaryOutcome::FailedContextGuard => "failed_context_guard",
    }
}

/// One summary-rejection category's stable wire label.
fn rejection_label(category: SummaryRejectionCategory) -> &'static str {
    match category {
        SummaryRejectionCategory::Empty => "empty",
        SummaryRejectionCategory::MarkdownFence => "markdown_fence",
        SummaryRejectionCategory::GeneratedTicketId => "generated_ticket_id",
        SummaryRejectionCategory::RefsFooter => "refs_footer",
        SummaryRejectionCategory::EmptyBody => "empty_body",
        SummaryRejectionCategory::InvalidFooter => "invalid_footer",
        SummaryRejectionCategory::MissingBlankLine => "missing_blank_line",
        SummaryRejectionCategory::LineOverLimit => "line_over_limit",
        SummaryRejectionCategory::InvalidHeaderOrPreamble => "invalid_header_or_preamble",
    }
}

/// A completion rate with one decimal place, or an em dash when the
/// denominator is zero.
fn completion_rate(completed: u64, runs: u64) -> String {
    if runs == 0 {
        "—".to_string()
    } else {
        format!("{:.1}%", completed as f64 * 100.0 / runs as f64)
    }
}

/// A mean whole-millisecond duration with one decimal place, or an em dash
/// when undefined. The quotient is carried in integer tenths so an upper-limit
/// total keeps every digit instead of rounding through f64.
fn mean_ms(total: u64, count: u64) -> String {
    if count == 0 {
        return "—".to_string();
    }
    let tenths = (u128::from(total) * 10 + u128::from(count) / 2) / u128::from(count);
    format!("{}.{} ms", tenths / 10, tenths % 10)
}

/// A cache hit rate with one decimal place, or an em dash when the role
/// reported no input tokens.
fn cache_hit_rate(usage: &TokenUsage) -> String {
    if usage.input_tokens == 0 {
        "—".to_string()
    } else {
        format!(
            "{:.1}%",
            usage.cached_input_tokens as f64 * 100.0 / usage.input_tokens as f64
        )
    }
}

/// A six-decimal USD total, or an em dash when no run was priced.
fn cost_total(total: f64, priced: bool) -> String {
    if priced {
        format!("${total:.6}")
    } else {
        "—".to_string()
    }
}

/// A six-decimal mean cost over completed tickets, or an em dash when there
/// is no completed ticket to divide by.
fn mean_cost(total: f64, completed_tickets: u64) -> String {
    if completed_tickets == 0 {
        "—".to_string()
    } else {
        format!("${:.6}", total / completed_tickets as f64)
    }
}

/// Classify one summary canonicalizer rejection reason into its stable
/// category.
pub fn classify_summary_rejection(reason: &str) -> SummaryRejectionCategory {
    if reason.contains("answer is empty") {
        return SummaryRejectionCategory::Empty;
    }
    if reason.contains("Markdown fence") {
        return SummaryRejectionCategory::MarkdownFence;
    }
    if reason.contains("generated ticket id") {
        return SummaryRejectionCategory::GeneratedTicketId;
    }
    if reason.contains("Refs:") {
        return SummaryRejectionCategory::RefsFooter;
    }
    if reason.contains("no body") || reason.contains("non-empty body") {
        return SummaryRejectionCategory::EmptyBody;
    }
    // The invalid-footer reason names the surrounding blank line too, so the
    // footer check has to come before the missing-blank-line check.
    if reason.contains("footer") {
        return SummaryRejectionCategory::InvalidFooter;
    }
    if reason.contains("blank line") {
        return SummaryRejectionCategory::MissingBlankLine;
    }
    if reason.contains("body line is")
        || reason.contains("characters; the limit")
        || reason.contains("characters long")
        || (reason.contains("the description is") && reason.contains("characters"))
    {
        return SummaryRejectionCategory::LineOverLimit;
    }
    SummaryRejectionCategory::InvalidHeaderOrPreamble
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loops::LoopTelemetry;
    use crate::orchestrator::{AttemptOutcomeTag, TicketExecutionMetrics, TicketStatusTag};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh scratch directory for one test, unique to the process and case.
    fn scratch_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ejaj-metrics-test-{}-{id}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("the scratch directory should be creatable");
        dir
    }

    /// The fixed digest section headings, in the order a session digest
    /// always renders them.
    const DIGEST_SECTIONS: [&str; 6] = [
        "## Handoff Artifacts",
        "## Terminal State",
        "## Queue Status",
        "## Trajectories",
        "## Error Samples",
        "## Spill Inventory",
    ];

    /// Assert every fixed digest section appears once and in the fixed order.
    fn assert_digest_section_order(digest: &str) {
        let mut previous = None;
        for heading in DIGEST_SECTIONS {
            let index = digest
                .find(heading)
                .unwrap_or_else(|| panic!("the digest must contain the {heading} section"));
            if let Some(previous) = previous {
                assert!(
                    index > previous,
                    "{heading} must follow the previous section in the fixed order"
                );
            }
            previous = Some(index);
        }
    }

    /// Write the queue-status document a session's ticket directory carries.
    fn write_queue_status(session: &Path, statuses: &serde_json::Value) {
        let tickets = session.join("tickets");
        fs::create_dir_all(&tickets).expect("the ticket directory should be creatable");
        fs::write(
            tickets.join("queue-status.json"),
            serde_json::to_vec(statuses).expect("the queue status should serialize"),
        )
        .expect("the queue status should persist");
    }

    /// Count the newline characters at the very end of a document.
    fn trailing_newline_count(text: &str) -> usize {
        text.chars()
            .rev()
            .take_while(|character| *character == '\n')
            .count()
    }

    /// The fixed scorecard section order every rendered report preserves.
    const REPORT_SECTIONS: [&str; 10] = [
        "# ejaj Execution Metrics",
        "## Mode Summary",
        "## Elapsed & Cost",
        "## Terminal Outcomes",
        "## Provider Roles",
        "## Queue Funnel",
        "## Triage & Fresh-Session Retries",
        "## Transition Gate",
        "## Review & Summary",
        "## Queue Loop & Tool Friction",
    ];

    /// Assert every fixed section appears once and in the fixed order.
    fn assert_section_order(report: &str) {
        let mut previous = None;
        for heading in REPORT_SECTIONS {
            let index = report
                .find(heading)
                .unwrap_or_else(|| panic!("the report must contain the {heading} section"));
            if let Some(previous) = previous {
                assert!(
                    index > previous,
                    "{heading} must follow the previous section in the fixed order"
                );
            }
            previous = Some(index);
        }
    }

    /// The report text from one heading up to the next level-two heading.
    fn report_section<'a>(report: &'a str, heading: &str) -> &'a str {
        let start = report
            .find(heading)
            .unwrap_or_else(|| panic!("the report must contain {heading}"));
        let content = start + heading.len();
        let end = report[content..]
            .find("\n## ")
            .map(|offset| content + offset + 1)
            .unwrap_or(report.len());
        &report[start..end]
    }

    /// The recent-sessions table section, ending before any appended session
    /// expansion so a table assertion never swallows an expansion section.
    fn table_section(digest: &str) -> &str {
        let heading = "## Recent & Incomplete Sessions";
        let start = digest
            .find(heading)
            .unwrap_or_else(|| panic!("the digest must contain {heading}"));
        let end = digest[start..]
            .find("\n\n# Session Digest")
            .map(|offset| start + offset + 1)
            .unwrap_or(digest.len());
        &digest[start..end]
    }

    /// Whether the report contains exactly this whole line.
    fn has_line(report: &str, expected: &str) -> bool {
        report.lines().any(|line| line == expected)
    }

    /// Persist one session's run metrics as real JSON under the corpus root.
    fn write_session_metrics(corpus: &Path, session: &str, metrics: &RunMetrics) {
        let dir = corpus.join(session);
        fs::create_dir_all(&dir).expect("the session directory should be creatable");
        fs::write(
            dir.join(METRICS_FILE_NAME),
            serde_json::to_vec_pretty(metrics).expect("the run metrics should serialize"),
        )
        .expect("the run metrics should persist");
    }

    /// A minimal analyzed run with only the fields a given test needs changed.
    fn base_session(mode: &str, outcome: TerminalOutcome, elapsed_ms: u64) -> RunMetrics {
        RunMetrics {
            schema_version: METRICS_SCHEMA_VERSION,
            mode: mode.to_string(),
            terminal_outcome: outcome,
            elapsed_ms,
            ..RunMetrics::default()
        }
    }

    /// One triage record with explicit report counts and repair indicators.
    fn triage_record(attempted: Option<bool>, succeeded: Option<bool>) -> TriageMetrics {
        TriageMetrics {
            pass: PassMetrics {
                elapsed_ms: 50,
                outcome: PassOutcome::Handoff,
                retried: false,
                retry_reason: None,
                succeeded: true,
            },
            draft_count: Some(3),
            ready_count: Some(2),
            done_count: Some(1),
            blocked_count: Some(0),
            queue_authorized: Some(true),
            repair_attempted: attempted,
            repair_succeeded: succeeded,
        }
    }

    /// One provider-role usage record with explicit counters and tokens.
    fn provider_role(
        role: &str,
        invocations: u64,
        steps: u64,
        http_requests: u64,
        http_retries: u64,
        tokens: [u64; 4],
        cost: Option<f64>,
    ) -> ProviderRoleMetrics {
        ProviderRoleMetrics {
            role: role.to_string(),
            model: format!("{role}-model"),
            invocations,
            steps,
            http_requests,
            http_retries,
            usage: TokenUsage {
                input_tokens: tokens[0],
                cached_input_tokens: tokens[1],
                output_tokens: tokens[2],
                reasoning_tokens: tokens[3],
            },
            estimated_cost_usd: cost,
        }
    }

    /// One ticket execution record with its attempt and ending tags.
    fn ticket_record(
        id: &str,
        attempts: u64,
        status: TicketStatusTag,
        first_outcome: Option<AttemptOutcomeTag>,
        escalated: bool,
    ) -> TicketExecutionMetrics {
        TicketExecutionMetrics {
            ticket_id: id.to_string(),
            attempt_count: attempts,
            first_attempt_outcome: first_outcome,
            retry_escalated: escalated,
            final_status: status,
            ..TicketExecutionMetrics::default()
        }
    }

    /// One queue round carrying the given ticket records.
    fn queue_round_record(round: u64, tickets: Vec<TicketExecutionMetrics>) -> QueueRoundRecord {
        QueueRoundRecord {
            round,
            outcome: QueueRoundOutcome::Resolved,
            metrics: QueueRoundMetrics {
                tickets,
                ..QueueRoundMetrics::default()
            },
        }
    }

    /// One review round with its convergence outcome and retry flags.
    fn review_round_record(
        round: u64,
        outcome: ReviewRoundOutcome,
        retried: bool,
        succeeded: bool,
    ) -> ReviewRoundMetrics {
        ReviewRoundMetrics {
            round,
            outcome,
            retried,
            succeeded,
            ..ReviewRoundMetrics::default()
        }
    }

    /// The first multi-session run: a completed mid run with triage, a rescued
    /// escalation, review convergence, summary rejection and tool friction.
    fn first_corpus_session() -> RunMetrics {
        let mut first_ticket = ticket_record(
            "t1",
            1,
            TicketStatusTag::Completed,
            Some(AttemptOutcomeTag::Complete),
            false,
        );
        first_ticket.telemetry = LoopTelemetry {
            elapsed_ms: 100,
            bash_calls: 2,
            bash_failures: 1,
            bash_output_spills: 1,
            execute_script_calls: 3,
            execute_script_failures: 1,
            execute_script_timeouts: 1,
            rejected_control_tool_calls: 1,
            tier1_compactions: 1,
            tier2_summaries_accepted: 1,
            overflow_compaction_recoveries: 1,
            repeated_tool_warnings: 2,
            ..LoopTelemetry::default()
        };
        let mut second_ticket = ticket_record(
            "t2",
            2,
            TicketStatusTag::Completed,
            Some(AttemptOutcomeTag::TurnEnd),
            true,
        );
        second_ticket.telemetry = LoopTelemetry {
            elapsed_ms: 200,
            bash_calls: 1,
            execute_script_calls: 2,
            rejected_other_tool_calls: 1,
            tier1_compactions: 2,
            tier2_summary_failures: 1,
            truncation_recoveries: 1,
            repeated_tool_warnings: 1,
            repeated_tool_aborts: 1,
            ..LoopTelemetry::default()
        };
        let third_ticket = ticket_record(
            "t3",
            2,
            TicketStatusTag::Failed,
            Some(AttemptOutcomeTag::FailedApi),
            false,
        );

        let mut metrics = base_session("mid", TerminalOutcome::Complete, 1_000);
        metrics.estimated_cost_usd = Some(2.0);
        metrics.provider_roles = vec![
            provider_role("mid", 2, 4, 5, 1, [100, 50, 20, 5], Some(1.5)),
            provider_role("smoll", 1, 1, 1, 0, [50, 0, 10, 0], Some(0.5)),
        ];
        metrics.triage = Some(TriageMetrics {
            pass: PassMetrics {
                elapsed_ms: 50,
                outcome: PassOutcome::Handoff,
                retried: false,
                retry_reason: None,
                succeeded: true,
            },
            draft_count: Some(3),
            ready_count: Some(2),
            done_count: Some(1),
            blocked_count: Some(0),
            queue_authorized: Some(true),
            ..TriageMetrics::default()
        });
        metrics.queue_rounds = vec![queue_round_record(
            1,
            vec![first_ticket, second_ticket, third_ticket],
        )];
        metrics.transition_gate = TransitionGateMetrics {
            runs: 2,
            failures: 1,
            elapsed_ms: 300,
        };
        metrics.review_rounds = vec![
            review_round_record(1, ReviewRoundOutcome::FixesQueued, true, true),
            review_round_record(2, ReviewRoundOutcome::CircuitBroken, false, false),
        ];
        metrics.summary = Some(SummaryMetrics {
            elapsed_ms: 90,
            outcome: SummaryOutcome::Accepted,
            candidates_generated: 2,
            accepted: true,
            rejected_candidates: vec![SummaryRejectionCategory::MarkdownFence],
        });
        metrics.spec_pass = Some(PassMetrics {
            elapsed_ms: 10,
            outcome: PassOutcome::Handoff,
            retried: true,
            retry_reason: Some("ended its turn".to_string()),
            succeeded: true,
        });
        metrics.tickets_pass = Some(PassMetrics {
            elapsed_ms: 20,
            outcome: PassOutcome::Handoff,
            retried: false,
            retry_reason: None,
            succeeded: true,
        });
        metrics
    }

    /// The second multi-session run: an unpriced mid run that ended in retry,
    /// so its cost never enters the priced-run denominators.
    fn second_corpus_session() -> RunMetrics {
        let mut metrics = base_session("mid", TerminalOutcome::Retry, 500);
        metrics.terminal_detail = Some("review".to_string());
        metrics.provider_roles = vec![provider_role("mid", 1, 2, 2, 1, [100, 50, 0, 0], None)];
        metrics.queue_rounds = vec![queue_round_record(
            1,
            vec![ticket_record(
                "t4",
                1,
                TicketStatusTag::Failed,
                Some(AttemptOutcomeTag::FailedMalformed),
                false,
            )],
        )];
        metrics.transition_gate = TransitionGateMetrics {
            runs: 1,
            failures: 0,
            elapsed_ms: 100,
        };
        metrics.review_rounds = vec![review_round_record(
            1,
            ReviewRoundOutcome::Passed,
            false,
            true,
        )];
        metrics
    }

    /// The third multi-session run: a completed, priced hybrid run whose only
    /// role is giga, used to prove lexical mode and role ordering.
    fn hybrid_corpus_session() -> RunMetrics {
        let mut metrics = base_session("hybrid", TerminalOutcome::Complete, 250);
        metrics.estimated_cost_usd = Some(1.0);
        metrics.provider_roles = vec![provider_role(
            "giga",
            1,
            3,
            2,
            0,
            [1_000, 250, 100, 0],
            Some(1.0),
        )];
        metrics
    }

    /// One trajectory JSON value in the production shape, with telemetry
    /// counters that deliberately differ from the step count so a reader can
    /// tell which source each aggregate came from.
    fn trajectory(
        role: &str,
        steps_taken: u64,
        send_attempts: u64,
        transient_retries: u64,
        usage: [u64; 4],
    ) -> serde_json::Value {
        serde_json::json!({
            "phase": "code",
            "role": role,
            "model": format!("{role}-model"),
            "steps_taken": steps_taken,
            "exit_status": "complete",
            "messages": [],
            "telemetry": {
                "provider_send_attempts": send_attempts,
                "transient_retries": transient_retries,
                "bash_calls": 999,
                "execute_script_calls": 999,
                "token_usage": {
                    "input_tokens": usage[0],
                    "cached_input_tokens": usage[1],
                    "output_tokens": usage[2],
                    "reasoning_tokens": usage[3]
                }
            }
        })
    }

    /// Write one serialized trajectory entry under dir.
    fn write_trajectory(dir: &Path, name: &str, record: &serde_json::Value) {
        fs::write(dir.join(name), serde_json::to_vec_pretty(record).unwrap())
            .expect("the trajectory should be writable");
    }

    /// Write one trajectory document under a session's trajectories directory.
    fn write_session_trajectory(session: &Path, name: &str, record: &serde_json::Value) {
        let dir = session.join("trajectories");
        fs::create_dir_all(&dir).expect("the trajectories directory should be creatable");
        write_trajectory(&dir, name, record);
    }

    /// One session trajectory carrying explicit aggregate counters, in the
    /// production wire shape.
    fn aggregate_trajectory(
        steps_taken: u64,
        execute_script_failures: u64,
        bash_failures: u64,
        rejected_control_tool_calls: u64,
        tier1_compactions: u64,
        tier2_summaries_accepted: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "phase": "code",
            "role": "mid",
            "model": "mid-model",
            "steps_taken": steps_taken,
            "exit_status": "complete",
            "messages": [],
            "telemetry": {
                "execute_script_failures": execute_script_failures,
                "bash_failures": bash_failures,
                "rejected_control_tool_calls": rejected_control_tool_calls,
                "tier1_compactions": tier1_compactions,
                "tier2_summaries_accepted": tier2_summaries_accepted,
            },
        })
    }

    /// Write one save_spill-formatted log under a session's tools-output
    /// directory and return the exact byte size that was persisted.
    fn write_spill_log(session: &Path, name: &str, command: &str, output: &[u8]) -> usize {
        let dir = session.join("tools-output");
        fs::create_dir_all(&dir).expect("the spill directory should be creatable");
        let mut contents = Vec::new();
        contents.extend_from_slice(b"Command:\n");
        contents.extend_from_slice(command.as_bytes());
        contents.extend_from_slice(b"\n\nOutput:\n");
        contents.extend_from_slice(output);
        let size = contents.len();
        fs::write(dir.join(name), contents).expect("the spill log should persist");
        size
    }

    /// A mid-mode configuration with no rates: enough for the pure aggregation
    /// tests, which do not price anything.
    fn unpriced_config() -> Config {
        Config::new("http://mid.test/v1/chat/completions", "mid-model", None)
    }

    /// A hybrid configuration where every role is active, still with no rates.
    fn multi_role_config() -> Config {
        Config::new("http://mid.test/v1/chat/completions", "mid-model", None)
            .with_mode(crate::llm::Mode::Hybrid)
            .with_giga("http://giga.test/v1/responses", "giga-model", None)
            .with_smoll("http://smoll.test/v1/messages", "smoll-model", "sk-smoll")
    }

    /// Contract and invariant: a fully populated post-handoff document
    /// serializes every Section 4 field under its stable versioned name and
    /// shape, and no superseded name survives beside it.
    #[test]
    fn when_run_metrics_are_serialized_given_schema_two_transition_failures_then_persists_all_gate_counters()
     {
        let metrics = RunMetrics {
            schema_version: METRICS_SCHEMA_VERSION,
            mode: "hybrid".to_string(),
            provider_models: BTreeMap::from([
                ("giga".to_string(), "giga-model".to_string()),
                ("mid".to_string(), "mid-model".to_string()),
                ("smoll".to_string(), "smoll-model".to_string()),
            ]),
            terminal_outcome: TerminalOutcome::Retry,
            terminal_detail: Some("review".to_string()),
            elapsed_ms: 12_345,
            plan_interview: PlanInterviewMetrics {
                turns: 3,
                elapsed_ms: 900,
            },
            spec_pass: Some(PassMetrics {
                elapsed_ms: 1_000,
                outcome: PassOutcome::Handoff,
                retried: false,
                retry_reason: None,
                succeeded: true,
            }),
            tickets_pass: Some(PassMetrics {
                elapsed_ms: 1_100,
                outcome: PassOutcome::Handoff,
                retried: true,
                retry_reason: Some("ended early (malformed response)".to_string()),
                succeeded: true,
            }),
            triage: Some(TriageMetrics {
                pass: PassMetrics {
                    elapsed_ms: 1_200,
                    outcome: PassOutcome::Handoff,
                    retried: false,
                    retry_reason: None,
                    succeeded: true,
                },
                draft_count: Some(3),
                ready_count: Some(2),
                done_count: Some(1),
                blocked_count: Some(0),
                queue_authorized: Some(true),
                ..TriageMetrics::default()
            }),
            queue_rounds: vec![QueueRoundRecord {
                round: 1,
                outcome: QueueRoundOutcome::Resolved,
                metrics: QueueRoundMetrics::default(),
            }],
            transition_gate: TransitionGateMetrics {
                runs: 3,
                failures: 2,
                elapsed_ms: 400,
            },
            review_rounds: vec![ReviewRoundMetrics {
                round: 1,
                elapsed_ms: 1_500,
                outcome: ReviewRoundOutcome::FixesQueued,
                retried: true,
                retry_reason: Some("ended its turn".to_string()),
                succeeded: true,
                findings: Some(2),
                fixes: Some(1),
            }],
            summary: Some(SummaryMetrics {
                elapsed_ms: 800,
                outcome: SummaryOutcome::Accepted,
                candidates_generated: 2,
                accepted: true,
                rejected_candidates: vec![SummaryRejectionCategory::MarkdownFence],
            }),
            provider_roles: vec![ProviderRoleMetrics {
                role: "mid".to_string(),
                model: "mid-model".to_string(),
                invocations: 4,
                steps: 9,
                http_requests: 7,
                http_retries: 2,
                usage: TokenUsage {
                    input_tokens: 100,
                    cached_input_tokens: 20,
                    output_tokens: 30,
                    reasoning_tokens: 5,
                },
                estimated_cost_usd: Some(0.5),
            }],
            http_requests: 7,
            http_retries: 2,
            estimated_cost_usd: Some(0.5),
            dirty_handling: None,
        };

        let value = serde_json::to_value(&metrics).unwrap();
        assert_eq!(value["schema_version"], 2);
        assert_eq!(value["mode"], "hybrid");
        assert_eq!(value["provider_models"]["mid"], "mid-model");
        assert_eq!(value["provider_models"]["giga"], "giga-model");
        assert_eq!(value["provider_models"]["smoll"], "smoll-model");
        assert_eq!(value["terminal_outcome"], "retry");
        assert_eq!(value["terminal_detail"], "review");
        assert_eq!(value["elapsed_ms"], 12_345);
        assert_eq!(value["plan_interview"]["turns"], 3);
        assert_eq!(value["plan_interview"]["elapsed_ms"], 900);
        assert_eq!(value["spec_pass"]["elapsed_ms"], 1_000);
        assert_eq!(value["spec_pass"]["outcome"], "handoff");
        assert_eq!(value["spec_pass"]["retried"], false);
        assert_eq!(value["spec_pass"]["succeeded"], true);
        assert!(value["spec_pass"].get("retry_reason").is_none());
        assert_eq!(value["tickets_pass"]["retried"], true);
        assert_eq!(
            value["tickets_pass"]["retry_reason"],
            "ended early (malformed response)"
        );
        assert_eq!(value["triage"]["draft_count"], 3);
        assert_eq!(value["triage"]["ready_count"], 2);
        assert_eq!(value["triage"]["done_count"], 1);
        assert_eq!(value["triage"]["blocked_count"], 0);
        assert_eq!(value["triage"]["queue_authorized"], true);
        assert_eq!(
            value["queue_rounds"][0]["metrics"]["tickets"]
                .as_array()
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(value["queue_rounds"][0]["round"], 1);
        assert_eq!(value["queue_rounds"][0]["outcome"], "resolved");
        assert_eq!(value["transition_gate"]["runs"], 3);
        assert_eq!(value["transition_gate"]["failures"], 2);
        assert_eq!(value["transition_gate"]["elapsed_ms"], 400);
        assert!(value["transition_gate"].get("command").is_none());
        assert!(value["transition_gate"].get("total_elapsed_ms").is_none());
        assert_eq!(value["review_rounds"][0]["round"], 1);
        assert_eq!(value["review_rounds"][0]["elapsed_ms"], 1_500);
        assert_eq!(value["review_rounds"][0]["outcome"], "fixes_queued");
        assert_eq!(value["review_rounds"][0]["retried"], true);
        assert_eq!(value["review_rounds"][0]["retry_reason"], "ended its turn");
        assert_eq!(value["review_rounds"][0]["succeeded"], true);
        assert_eq!(value["review_rounds"][0]["findings"], 2);
        assert_eq!(value["review_rounds"][0]["fixes"], 1);
        assert_eq!(value["summary"]["outcome"], "accepted");
        assert_eq!(value["summary"]["candidates_generated"], 2);
        assert_eq!(value["summary"]["accepted"], true);
        assert_eq!(value["summary"]["rejected_candidates"][0], "markdown_fence");
        assert_eq!(value["provider_roles"][0]["role"], "mid");
        assert_eq!(value["provider_roles"][0]["model"], "mid-model");
        assert_eq!(value["provider_roles"][0]["invocations"], 4);
        assert_eq!(value["provider_roles"][0]["steps"], 9);
        assert_eq!(value["provider_roles"][0]["http_requests"], 7);
        assert_eq!(value["provider_roles"][0]["http_retries"], 2);
        assert_eq!(value["provider_roles"][0]["input_tokens"], 100);
        assert_eq!(value["provider_roles"][0]["cached_input_tokens"], 20);
        assert_eq!(value["provider_roles"][0]["output_tokens"], 30);
        assert_eq!(value["provider_roles"][0]["reasoning_tokens"], 5);
        assert_eq!(value["provider_roles"][0]["estimated_cost_usd"], 0.5);
        assert_eq!(value["http_requests"], 7);
        assert_eq!(value["http_retries"], 2);
        assert_eq!(value["estimated_cost_usd"], 0.5);
        for superseded in [
            "spec",
            "role_usage",
            "total_elapsed_ms",
            "total_estimated_cost_usd",
            "review_stalled_breaker_tripped",
            "mid_model",
            "giga_model",
            "smoll_model",
            "total_http_requests",
            "total_http_retries",
        ] {
            assert!(
                value.get(superseded).is_none(),
                "the superseded {superseded} name is not part of the contract"
            );
        }
        for superseded_review in [
            "verdict",
            "convergence",
            "findings_count",
            "fix_tickets_emitted",
        ] {
            assert!(
                value["review_rounds"][0].get(superseded_review).is_none(),
                "the superseded review field {superseded_review} is not part of the contract"
            );
        }

        let empty_optional = RunMetrics {
            schema_version: METRICS_SCHEMA_VERSION,
            mode: "mid".to_string(),
            terminal_outcome: TerminalOutcome::Complete,
            ..RunMetrics::default()
        };
        let empty_value = serde_json::to_value(&empty_optional).unwrap();
        for omitted in [
            "terminal_detail",
            "spec_pass",
            "tickets_pass",
            "triage",
            "summary",
            "estimated_cost_usd",
        ] {
            assert!(
                empty_value.get(omitted).is_none(),
                "an unattempted or absent optional field {omitted} must be omitted"
            );
        }
    }

    /// Contract: every pass outcome carries one fixed wire label, its handoff
    /// answer and -- only when a retry actually ran -- the first attempt's
    /// human-readable reason.
    #[test]
    fn when_pass_outcomes_vary_given_handoff_turn_end_and_failures_then_serializes_stable_labels() {
        let cases = [
            (PassOutcome::Handoff, "handoff", true),
            (PassOutcome::TurnEnd, "turn_end", false),
            (PassOutcome::FailedApi, "failed_api", false),
            (PassOutcome::FailedTransport, "failed_transport", false),
            (PassOutcome::FailedMalformed, "failed_malformed", false),
            (PassOutcome::FailedStepLimit, "failed_step_limit", false),
            (
                PassOutcome::FailedContextGuard,
                "failed_context_guard",
                false,
            ),
        ];
        for (outcome, wire, succeeded) in cases {
            let record = PassMetrics {
                elapsed_ms: 7,
                outcome,
                retried: true,
                retry_reason: Some("ended its turn".to_string()),
                succeeded,
            };
            let value = serde_json::to_value(&record).unwrap();
            assert_eq!(value["outcome"], wire, "the stable {wire} label");
            assert_eq!(value["succeeded"], succeeded);
            assert_eq!(value["retried"], true);
            assert_eq!(value["retry_reason"], "ended its turn");
            assert_eq!(value["elapsed_ms"], 7);
        }

        let failed_retry = PassMetrics {
            elapsed_ms: 9,
            outcome: PassOutcome::FailedMalformed,
            retried: true,
            retry_reason: Some("ended early (malformed response)".to_string()),
            succeeded: false,
        };
        let value = serde_json::to_value(&failed_retry).unwrap();
        assert_eq!(value["outcome"], "failed_malformed");
        assert_eq!(value["retry_reason"], "ended early (malformed response)");

        let not_retried = PassMetrics {
            elapsed_ms: 9,
            outcome: PassOutcome::FailedApi,
            retried: false,
            retry_reason: None,
            succeeded: false,
        };
        let value = serde_json::to_value(&not_retried).unwrap();
        assert_eq!(value["outcome"], "failed_api");
        assert!(
            value.get("retry_reason").is_none(),
            "a pass that never retried has no first-attempt reason"
        );
    }

    /// Edge case: a triage pass that reached no report still records its own
    /// outcome and timing, but omits every report-derived count and the queue
    /// authorization it could not have answered.
    #[test]
    fn when_triage_ends_without_report_given_no_handoff_then_omits_report_counts_and_authorization()
    {
        let triage = TriageMetrics {
            pass: PassMetrics {
                elapsed_ms: 250,
                outcome: PassOutcome::TurnEnd,
                retried: true,
                retry_reason: Some("ended its turn".to_string()),
                succeeded: false,
            },
            ..TriageMetrics::default()
        };
        let value = serde_json::to_value(&triage).unwrap();
        assert_eq!(value["outcome"], "turn_end");
        assert_eq!(value["elapsed_ms"], 250);
        assert_eq!(value["succeeded"], false);
        assert_eq!(value["retried"], true);
        assert_eq!(value["retry_reason"], "ended its turn");
        for omitted in [
            "draft_count",
            "ready_count",
            "done_count",
            "blocked_count",
            "queue_authorized",
        ] {
            assert!(
                value.get(omitted).is_none(),
                "a report-absent triage record omits {omitted}"
            );
        }
    }

    /// Core entry-point behavior: a triage record that never attempted a
    /// repair keeps its existing serialized shape and schema version, with no
    /// repair indicator keys at all.
    #[test]
    fn when_repair_metrics_are_serialized_given_no_repair_attempt_then_omits_repair_indicators() {
        let mut metrics = base_session("mid", TerminalOutcome::Complete, 1_000);
        metrics.triage = Some(triage_record(None, None));

        let value = serde_json::to_value(&metrics).unwrap();
        assert_eq!(value["schema_version"], 2);
        assert_eq!(value["mode"], "mid");
        assert_eq!(value["terminal_outcome"], "complete");
        assert_eq!(value["elapsed_ms"], 1_000);

        let triage = &value["triage"];
        assert_eq!(triage["outcome"], "handoff");
        assert_eq!(triage["elapsed_ms"], 50);
        assert_eq!(triage["retried"], false);
        assert_eq!(triage["succeeded"], true);
        assert_eq!(triage["draft_count"], 3);
        assert_eq!(triage["ready_count"], 2);
        assert_eq!(triage["done_count"], 1);
        assert_eq!(triage["blocked_count"], 0);
        assert_eq!(triage["queue_authorized"], true);

        let mut keys: Vec<&str> = triage
            .as_object()
            .expect("the triage record is an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "blocked_count",
                "done_count",
                "draft_count",
                "elapsed_ms",
                "outcome",
                "queue_authorized",
                "ready_count",
                "retried",
                "succeeded",
            ],
            "a no-repair triage record keeps exactly its existing fields"
        );
        assert!(
            triage.get("repair_attempted").is_none(),
            "a triage record that never attempted repair has no repair_attempted key"
        );
        assert!(
            triage.get("repair_succeeded").is_none(),
            "a triage record that never attempted repair has no repair_succeeded key"
        );
    }

    /// Edge case: an older serialized triage record that predates the repair
    /// indicators deserializes both omitted fields as absent, and every field
    /// it did carry keeps its value.
    #[test]
    fn when_repair_metrics_are_deserialized_given_older_record_then_defaults_indicators_to_none() {
        let older = r#"{
            "elapsed_ms": 75,
            "outcome": "handoff",
            "retried": true,
            "retry_reason": "ended its turn",
            "succeeded": false,
            "draft_count": 4,
            "ready_count": 2,
            "done_count": 1,
            "blocked_count": 1,
            "queue_authorized": false
        }"#;

        let triage: TriageMetrics = serde_json::from_str(older).unwrap();
        assert_eq!(triage.pass.elapsed_ms, 75);
        assert_eq!(triage.pass.outcome, PassOutcome::Handoff);
        assert!(triage.pass.retried);
        assert_eq!(triage.pass.retry_reason, Some("ended its turn".to_string()));
        assert!(!triage.pass.succeeded);
        assert_eq!(triage.draft_count, Some(4));
        assert_eq!(triage.ready_count, Some(2));
        assert_eq!(triage.done_count, Some(1));
        assert_eq!(triage.blocked_count, Some(1));
        assert_eq!(triage.queue_authorized, Some(false));
        assert_eq!(triage.repair_attempted, None);
        assert_eq!(triage.repair_succeeded, None);
    }

    /// Contract: each explicit repair outcome, including an explicit false,
    /// serializes and deserializes unchanged and independently of the other
    /// indicator.
    #[test]
    fn when_repair_metrics_are_round_tripped_given_explicit_outcomes_then_preserves_both_indicators()
     {
        let cases = [
            (Some(true), Some(true)),
            (Some(true), Some(false)),
            (Some(false), Some(true)),
            (Some(false), None),
            (None, Some(false)),
        ];
        for (attempted, succeeded) in cases {
            let original = triage_record(attempted, succeeded);
            let wire = serde_json::to_string(&original).unwrap();
            let round_tripped: TriageMetrics = serde_json::from_str(&wire).unwrap();
            assert_eq!(
                round_tripped, original,
                "the {attempted:?}/{succeeded:?} repair indicators survive a round trip"
            );
            assert_eq!(round_tripped.repair_attempted, attempted);
            assert_eq!(round_tripped.repair_succeeded, succeeded);
            assert_eq!(round_tripped.pass.elapsed_ms, 50);
            assert_eq!(round_tripped.pass.outcome, PassOutcome::Handoff);
            assert_eq!(round_tripped.draft_count, Some(3));
            assert_eq!(round_tripped.queue_authorized, Some(true));

            let value = serde_json::to_value(&original).unwrap();
            match attempted {
                Some(expected) => assert_eq!(value["repair_attempted"], expected),
                None => assert!(value.get("repair_attempted").is_none()),
            }
            match succeeded {
                Some(expected) => assert_eq!(value["repair_succeeded"], expected),
                None => assert!(value.get("repair_succeeded").is_none()),
            }
        }
    }

    /// Contract: each configured mode advertises only the roles its routing
    /// serves, exactly once, with the configured model rather than the
    /// trajectory's wire echo.
    #[test]
    fn when_provider_roles_are_recorded_given_each_configured_mode_then_includes_only_active_roles_and_models()
     {
        type RoleExpectations<'a> = (&'a str, Config, &'a [(&'a str, &'a str)]);

        let root = scratch_dir("provider-roles-modes");
        let dir = root.join("trajectories");
        fs::create_dir_all(&dir).unwrap();
        write_trajectory(
            &dir,
            "a-mid.traj.json",
            &trajectory("mid", 1, 1, 0, [1, 0, 0, 0]),
        );
        write_trajectory(
            &dir,
            "b-giga.traj.json",
            &trajectory("giga", 1, 1, 0, [1, 0, 0, 0]),
        );
        write_trajectory(
            &dir,
            "c-smoll.traj.json",
            &trajectory("smoll", 1, 1, 0, [1, 0, 0, 0]),
        );

        let mid = unpriced_config().with_smoll(
            "http://smoll.test/v1/messages",
            "smoll-model",
            "sk-smoll",
        );
        let cases: Vec<RoleExpectations<'_>> = vec![
            (
                "mid",
                mid,
                &[("mid", "mid-model"), ("smoll", "smoll-model")],
            ),
            (
                "hybrid",
                multi_role_config(),
                &[
                    ("mid", "mid-model"),
                    ("giga", "giga-model"),
                    ("smoll", "smoll-model"),
                ],
            ),
        ];
        for (label, config, expected) in cases {
            let roles = collect_trajectory_usage(&dir, &config).unwrap();
            let actual: Vec<(&str, &str)> = roles
                .iter()
                .map(|role| (role.role.as_str(), role.model.as_str()))
                .collect();
            assert_eq!(
                actual.as_slice(),
                expected,
                "{label}: only active roles and models"
            );

            let mut metrics = RunMetrics::default();
            metrics.record_provider_models(&config);
            metrics.record_provider_roles(roles);
            let value = serde_json::to_value(&metrics).unwrap();
            let models = value["provider_models"].as_object().unwrap();
            assert_eq!(
                models.len(),
                expected.len(),
                "{label}: one entry per active role"
            );
            for (role, model) in expected {
                assert_eq!(value["provider_models"][*role], *model, "{label}: {role}");
            }
            assert_eq!(
                value["provider_roles"].as_array().map(Vec::len),
                Some(expected.len()),
                "{label}: one role record per active role"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case: a trajectory without a canonical role or without a model is
    /// unusable and is skipped, while its valid sibling still aggregates.
    #[test]
    fn when_trajectory_entries_are_incomplete_given_missing_role_or_model_then_skips_unusable_file()
    {
        let root = scratch_dir("incomplete-trajectories");
        let dir = root.join("trajectories");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("a-no-role.traj.json"),
            serde_json::to_vec(&serde_json::json!({"model": "wire-model", "steps_taken": 9}))
                .unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("b-no-model.traj.json"),
            serde_json::to_vec(&serde_json::json!({"role": "mid", "steps_taken": 8})).unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("c-blank-model.traj.json"),
            serde_json::to_vec(
                &serde_json::json!({"role": "mid", "model": "   ", "steps_taken": 7}),
            )
            .unwrap(),
        )
        .unwrap();
        write_trajectory(
            &dir,
            "d-valid.traj.json",
            &trajectory("mid", 3, 2, 1, [10, 0, 5, 0]),
        );

        let roles = collect_trajectory_usage(&dir, &unpriced_config()).unwrap();
        assert_eq!(roles.len(), 1, "only the usable trajectory contributes");
        assert_eq!(roles[0].role, "mid");
        assert_eq!(
            roles[0].model, "mid-model",
            "the configured model is recorded"
        );
        assert_eq!(roles[0].invocations, 1);
        assert_eq!(roles[0].steps, 3);
        assert_eq!(roles[0].http_requests, 2);
        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: valid trajectory files are aggregated by
    /// role in lexical filename order, and each role record reports its own
    /// invocations, steps, send attempts, retries and token counters.
    #[test]
    fn when_trajectory_files_are_collected_given_lexically_ordered_valid_roles_then_aggregates_invocations_steps_requests_retries_and_tokens()
     {
        let root = scratch_dir("collect-ordered");
        let dir = root.join("trajectories");
        fs::create_dir_all(&dir).unwrap();
        write_trajectory(
            &dir,
            "a-code.traj.json",
            &trajectory("mid", 2, 3, 1, [100, 20, 30, 5]),
        );
        write_trajectory(
            &dir,
            "b-plan.traj.json",
            &trajectory("giga", 4, 5, 0, [200, 40, 60, 10]),
        );
        write_trajectory(
            &dir,
            "c-code-1.traj.json",
            &trajectory("mid", 5, 7, 2, [300, 60, 90, 15]),
        );
        fs::write(dir.join("notes.txt"), "not a trajectory").unwrap();

        let roles = collect_trajectory_usage(&dir, &multi_role_config())
            .expect("a readable trajectory directory should aggregate");

        assert_eq!(roles.len(), 2, "one record per canonical role");
        assert_eq!(
            roles[0].role, "mid",
            "the first lexical file names the first role"
        );
        assert_eq!(roles[0].invocations, 2);
        assert_eq!(roles[0].steps, 7);
        assert_eq!(roles[0].http_requests, 10);
        assert_eq!(roles[0].http_retries, 3);
        assert_eq!(
            roles[0].usage,
            TokenUsage {
                input_tokens: 400,
                cached_input_tokens: 80,
                output_tokens: 120,
                reasoning_tokens: 20,
            }
        );
        assert_eq!(roles[0].estimated_cost_usd, None);

        assert_eq!(roles[1].role, "giga");
        assert_eq!(roles[1].invocations, 1);
        assert_eq!(roles[1].steps, 4);
        assert_eq!(roles[1].http_requests, 5);
        assert_eq!(roles[1].http_retries, 0);
        assert_eq!(
            roles[1].usage,
            TokenUsage {
                input_tokens: 200,
                cached_input_tokens: 40,
                output_tokens: 60,
                reasoning_tokens: 10,
            }
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a missing directory, an empty directory and a mixed
    /// directory of malformed and unusable entries all stay best-effort, and
    /// only the usable invocation survives.
    #[test]
    fn when_trajectory_inputs_vary_given_missing_empty_malformed_and_unusable_files_then_keeps_only_usable_invocations()
     {
        let root = scratch_dir("collect-edge");
        let missing = root.join("missing");
        let empty = root.join("empty");
        fs::create_dir_all(empty.join("trajectories")).unwrap();
        let mixed = root.join("mixed");
        let mixed_dir = mixed.join("trajectories");
        fs::create_dir_all(&mixed_dir).unwrap();
        fs::write(mixed_dir.join("a-empty.traj.json"), "").unwrap();
        fs::write(mixed_dir.join("b-malformed.traj.json"), "{ not json").unwrap();
        fs::write(
            mixed_dir.join("c-no-role.traj.json"),
            serde_json::to_vec(&serde_json::json!({"steps_taken": 9})).unwrap(),
        )
        .unwrap();
        write_trajectory(
            &mixed_dir,
            "d-unknown-role.traj.json",
            &trajectory("hybrid", 1, 1, 1, [1, 1, 1, 1]),
        );
        fs::create_dir_all(mixed_dir.join("e-directory.traj.json")).unwrap();
        write_trajectory(
            &mixed_dir,
            "f-valid.traj.json",
            &trajectory("smoll", 3, 4, 1, [50, 5, 6, 7]),
        );
        fs::write(mixed_dir.join("g-notes.txt"), "not a trajectory").unwrap();

        let empty_dir = empty.join("trajectories");
        let cases = [
            ("missing", missing.as_path(), 0u64, None),
            ("empty", empty_dir.as_path(), 0u64, None),
            ("mixed", mixed_dir.as_path(), 1u64, Some("smoll")),
        ];

        for (name, dir, expected_invocations, expected_role) in cases {
            let roles = collect_trajectory_usage(dir, &multi_role_config())
                .unwrap_or_else(|error| panic!("{name} must stay best-effort: {error}"));
            assert_eq!(
                roles.len(),
                usize::from(expected_role.is_some()),
                "{name}: only a usable trajectory contributes a role"
            );
            if let Some(role) = expected_role {
                assert_eq!(roles[0].role, role, "{name}: the usable role survives");
                assert_eq!(roles[0].invocations, expected_invocations, "{name}");
                assert_eq!(roles[0].steps, 3, "{name}: the valid step count");
                assert_eq!(roles[0].http_requests, 4, "{name}: send attempts only");
                assert_eq!(roles[0].http_retries, 1, "{name}: transient retries only");
                assert_eq!(
                    roles[0].usage,
                    TokenUsage {
                        input_tokens: 50,
                        cached_input_tokens: 5,
                        output_tokens: 6,
                        reasoning_tokens: 7,
                    },
                    "{name}: the valid token counters"
                );
            } else {
                assert_eq!(expected_invocations, 0, "{name}: no usable invocation");
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract: every counter and every token field saturates independently at
    /// u64::MAX instead of wrapping.
    #[test]
    fn when_usage_sums_overflow_given_maximum_counters_and_tokens_then_saturates_every_total() {
        let root = scratch_dir("collect-saturation");
        let dir = root.join("trajectories");
        fs::create_dir_all(&dir).unwrap();
        write_trajectory(
            &dir,
            "a-first.traj.json",
            &trajectory(
                "mid",
                u64::MAX - 1,
                u64::MAX - 1,
                u64::MAX - 1,
                [u64::MAX - 1, u64::MAX - 1, u64::MAX - 1, u64::MAX - 1],
            ),
        );
        write_trajectory(
            &dir,
            "b-second.traj.json",
            &trajectory("mid", 7, 7, 7, [7, 7, 7, 7]),
        );

        let roles = collect_trajectory_usage(&dir, &unpriced_config()).unwrap();

        assert_eq!(roles.len(), 1);
        assert_eq!(
            roles[0].invocations, 2,
            "invocations count files, not steps"
        );
        assert_eq!(roles[0].steps, u64::MAX);
        assert_eq!(roles[0].http_requests, u64::MAX);
        assert_eq!(roles[0].http_retries, u64::MAX);
        assert_eq!(
            roles[0].usage,
            TokenUsage {
                input_tokens: u64::MAX,
                cached_input_tokens: u64::MAX,
                output_tokens: u64::MAX,
                reasoning_tokens: u64::MAX,
            }
        );

        let mut metrics = RunMetrics::default();
        metrics.record_provider_roles(roles);
        assert_eq!(metrics.http_requests, u64::MAX);
        assert_eq!(metrics.http_retries, u64::MAX);
        assert_eq!(metrics.provider_roles.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    /// A hybrid configuration whose three roles carry deliberately different
    /// rates; Smoll carries none at all.
    fn priced_config() -> Config {
        let values: Vec<(&str, &str)> = vec![
            ("AGENT_MODE", "hybrid"),
            ("LLM_MID_URL", "http://mid.test/v1/chat/completions"),
            ("LLM_MID_MODEL", "mid-model"),
            ("LLM_MID_API_KEY", "sk-mid"),
            ("LLM_MID_INPUT_PRICE_PER_MILLION_USD", "1.0"),
            ("LLM_MID_OUTPUT_PRICE_PER_MILLION_USD", "5.0"),
            ("LLM_GIGA_URL", "http://giga.test/v1/responses"),
            ("LLM_GIGA_MODEL", "giga-model"),
            ("LLM_GIGA_API_KEY", "sk-giga"),
            ("LLM_GIGA_INPUT_PRICE_PER_MILLION_USD", "10.0"),
            ("LLM_GIGA_CACHED_INPUT_PRICE_PER_MILLION_USD", "2.0"),
            ("LLM_GIGA_OUTPUT_PRICE_PER_MILLION_USD", "100.0"),
            ("LLM_SMOLL_URL", "http://smoll.test/v1/messages"),
            ("LLM_SMOLL_MODEL", "smoll-model"),
            ("LLM_SMOLL_API_KEY", "sk-smoll"),
        ];
        let environment = |name: &str| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        };
        Config::from_environment(&environment).expect("the priced fixture should configure")
    }

    /// Contract: each role is priced from its own rates, a missing cached rate
    /// falls back to that same role's input rate, and an unpriced role's
    /// estimate is omitted both from the record and from the root total.
    #[test]
    fn when_role_prices_vary_given_cached_rate_absent_or_role_unpriced_then_uses_local_fallback_and_omits_unpriced_costs()
     {
        let root = scratch_dir("collect-prices");
        let dir = root.join("trajectories");
        fs::create_dir_all(&dir).unwrap();
        write_trajectory(
            &dir,
            "a-mid.traj.json",
            &trajectory("mid", 2, 3, 1, [1_000_000, 500_000, 0, 0]),
        );
        write_trajectory(
            &dir,
            "b-giga.traj.json",
            &trajectory("giga", 4, 5, 2, [2_000_000, 1_000_000, 100_000, 0]),
        );
        write_trajectory(
            &dir,
            "c-smoll.traj.json",
            &trajectory("smoll", 1, 1, 0, [1_000_000, 0, 0, 0]),
        );

        let roles = collect_trajectory_usage(&dir, &priced_config())
            .expect("the priced trajectory directory should aggregate");
        assert_eq!(roles.len(), 3);
        assert_eq!(
            roles[0].estimated_cost_usd,
            Some(1.0),
            "mid's absent cached rate falls back to mid's own input rate"
        );
        assert_eq!(
            roles[1].estimated_cost_usd,
            Some(22.0),
            "giga prices uncached input, cached input and output at giga rates"
        );
        assert_eq!(
            roles[2].estimated_cost_usd, None,
            "an unpriced role has no estimate"
        );

        let smoll = serde_json::to_value(&roles[2]).unwrap();
        assert!(
            smoll.get("estimated_cost_usd").is_none(),
            "an unpriced role omits the estimate from the wire contract"
        );

        let unpriced_smoll = roles[2].clone();
        let mut metrics = RunMetrics::default();
        metrics.record_provider_roles(roles);
        assert_eq!(metrics.http_requests, 9);
        assert_eq!(metrics.http_retries, 3);
        assert_eq!(
            metrics.estimated_cost_usd,
            Some(23.0),
            "the root cost sums only the available role estimates"
        );

        let mut unpriced_only = RunMetrics::default();
        unpriced_only.record_provider_roles(vec![unpriced_smoll]);
        assert_eq!(
            unpriced_only.estimated_cost_usd, None,
            "a run whose only invoked role is unpriced omits the root estimate"
        );
        let unpriced_wire = serde_json::to_value(&unpriced_only).unwrap();
        assert!(
            unpriced_wire.get("estimated_cost_usd").is_none(),
            "the unpriced root estimate is omitted from the wire contract"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a document is written at the top of the session
    /// directory only when the resolved path has an exact .ejaj component.
    #[test]
    fn when_metrics_are_persisted_given_exact_ejaj_and_lookalike_paths_then_writes_only_for_exact_component()
     {
        let root = scratch_dir("persist");
        let metrics = RunMetrics {
            schema_version: METRICS_SCHEMA_VERSION,
            mode: "hybrid".to_string(),
            provider_models: BTreeMap::from([
                ("mid".to_string(), "mid-model".to_string()),
                ("giga".to_string(), "giga-model".to_string()),
            ]),
            terminal_outcome: TerminalOutcome::Complete,
            elapsed_ms: 1234,
            plan_interview: PlanInterviewMetrics {
                turns: 3,
                elapsed_ms: 900,
            },
            ..RunMetrics::default()
        };

        let relative_exact = PathBuf::from(".ejaj/run-1");
        let relative_exact_dir = root.join(&relative_exact);
        assert!(
            persist_run_metrics(&root, &relative_exact, &metrics).unwrap(),
            "a relative path with an exact .ejaj component is eligible"
        );
        let relative_file = relative_exact_dir.join(METRICS_FILE_NAME);
        assert!(
            relative_file.is_file(),
            "the document lands at the top of the session directory"
        );
        let payload: serde_json::Value =
            serde_json::from_slice(&fs::read(&relative_file).unwrap()).unwrap();
        assert_eq!(payload["schema_version"], 2);
        assert_eq!(payload["mode"], "hybrid");
        assert_eq!(payload["provider_models"]["mid"], "mid-model");
        assert_eq!(payload["provider_models"]["giga"], "giga-model");
        assert_eq!(payload["terminal_outcome"], "complete");
        assert_eq!(payload["elapsed_ms"], 1234);
        assert_eq!(payload["plan_interview"]["turns"], 3);
        assert!(
            payload["provider_models"].get("smoll").is_none(),
            "an inactive role is not advertised"
        );
        assert!(
            payload.get("estimated_cost_usd").is_none(),
            "an unpriced run omits the root estimate"
        );

        let absolute_exact = root.join("sessions").join(".ejaj").join("run-2");
        assert!(
            persist_run_metrics(&root, &absolute_exact, &metrics).unwrap(),
            "an absolute path with a nested exact .ejaj component is eligible"
        );
        assert!(absolute_exact.join(METRICS_FILE_NAME).is_file());

        let lookalikes = [
            ("suffix", PathBuf::from(".ejaj-extra/run-3")),
            ("prefix", PathBuf::from("not.ejaj/run-4")),
            ("plain", PathBuf::from("plain/run-5")),
        ];
        for (name, relative) in lookalikes {
            let dir = root.join(&relative);
            assert!(
                !persist_run_metrics(&root, &relative, &metrics).unwrap(),
                "{name}: a lookalike component is not eligible"
            );
            assert!(
                !dir.join(METRICS_FILE_NAME).exists(),
                "{name}: an ineligible destination is never written"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract: every known canonicalizer rejection maps to one fixed
    /// category, and an unknown reason deterministically takes the fallback.
    #[test]
    fn when_summary_rejection_reasons_vary_given_known_and_unknown_rejections_then_returns_stable_categories()
     {
        let cases = [
            (
                "the answer is empty: a summary is a header line, one blank line and a non-empty body",
                SummaryRejectionCategory::Empty,
                "empty",
            ),
            (
                "the answer carries a Markdown fence; a summary is plain text with no fence",
                SummaryRejectionCategory::MarkdownFence,
                "markdown_fence",
            ),
            (
                "the summary reproduces a generated ticket id; a summary refers to ticket work by title and status",
                SummaryRejectionCategory::GeneratedTicketId,
                "generated_ticket_id",
            ),
            (
                "a Refs: footer is not accepted: a footer line is one of Fixes #N",
                SummaryRejectionCategory::RefsFooter,
                "refs_footer",
            ),
            (
                "the footer line Fixes 12 is not in a final block separated from the body by one blank line",
                SummaryRejectionCategory::InvalidFooter,
                "invalid_footer",
            ),
            (
                "the header must be followed by exactly one blank line and then the body",
                SummaryRejectionCategory::MissingBlankLine,
                "missing_blank_line",
            ),
            (
                "a body line is 73 characters; every body line must be at most 72 characters",
                SummaryRejectionCategory::LineOverLimit,
                "line_over_limit",
            ),
            (
                "the summary has no body: the header must be followed by a blank line and then a non-empty body",
                SummaryRejectionCategory::EmptyBody,
                "empty_body",
            ),
            (
                "the header must start with one of the types feat, fix, docs; found nope: thing",
                SummaryRejectionCategory::InvalidHeaderOrPreamble,
                "invalid_header_or_preamble",
            ),
        ];

        for (reason, expected, wire) in cases {
            assert_eq!(
                classify_summary_rejection(reason),
                expected,
                "reason should classify as {wire}: {reason}"
            );
            assert_eq!(
                serde_json::to_string(&expected).unwrap(),
                format!("\"{wire}\""),
                "{wire} is the stable wire name"
            );
        }

        for reason in [
            "an unforeseen rejection reason",
            "another reason the classifier has never seen",
        ] {
            assert_eq!(
                classify_summary_rejection(reason),
                SummaryRejectionCategory::InvalidHeaderOrPreamble,
                "an unknown reason takes the deterministic fallback"
            );
        }
    }

    /// Core entry-point behavior: a missing corpus and an empty corpus both
    /// render a valid zero-run scorecard with no skipped metrics files.
    #[test]
    fn when_metrics_are_reported_given_missing_or_empty_corpus_then_shows_zero_runs() {
        let root = scratch_dir("corpus-empty");
        let missing = root.join("missing");
        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("notes.txt"), "a non-directory child is ignored").unwrap();

        let cases = [("missing", missing.as_path()), ("empty", empty.as_path())];
        for (name, dir) in cases {
            let report = render_corpus_report(dir)
                .unwrap_or_else(|error| panic!("{name}: every valid corpus renders: {error}"));
            assert_eq!(
                report.lines().next(),
                Some("0 runs analyzed, 0 metrics files skipped"),
                "{name}: the first physical line reports zero runs and zero skipped files: {report}"
            );
            assert_section_order(&report);
            assert!(
                report.ends_with('\n'),
                "{name}: the report ends with a newline"
            );
            assert!(
                !report.ends_with("\n\n"),
                "{name}: the report ends with exactly one newline"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a malformed, unsupported-schema or non-regular metrics
    /// file is counted once and skipped, a missing metrics file is not counted,
    /// and an adjacent valid session still contributes to the report.
    #[test]
    fn when_metrics_are_reported_given_malformed_or_unsupported_sessions_then_skips_them_and_continues()
     {
        #[derive(Clone, Copy)]
        enum Subject {
            Missing,
            Malformed,
            UnsupportedSchema,
            NonRegular,
            Valid,
        }

        let root = scratch_dir("corpus-mixed");
        let cases = [
            ("missing", Subject::Missing, 1u64, 0usize),
            ("malformed", Subject::Malformed, 1, 1),
            ("unsupported", Subject::UnsupportedSchema, 1, 1),
            ("non-regular", Subject::NonRegular, 1, 1),
            ("valid", Subject::Valid, 2, 0),
        ];

        for (name, subject, expected_runs, expected_skipped) in cases {
            let corpus = root.join(name);
            write_session_metrics(
                &corpus,
                "a-valid",
                &base_session("mid", TerminalOutcome::Complete, 100),
            );
            let subject_dir = corpus.join("b-subject");
            match subject {
                Subject::Missing => {
                    fs::create_dir_all(&subject_dir).unwrap();
                }
                Subject::Malformed => {
                    fs::create_dir_all(&subject_dir).unwrap();
                    fs::write(subject_dir.join(METRICS_FILE_NAME), "{ not json").unwrap();
                }
                Subject::UnsupportedSchema => {
                    let mut metrics = base_session("mid", TerminalOutcome::Complete, 999);
                    metrics.schema_version = METRICS_SCHEMA_VERSION - 1;
                    write_session_metrics(&corpus, "b-subject", &metrics);
                }
                Subject::NonRegular => {
                    fs::create_dir_all(subject_dir.join(METRICS_FILE_NAME)).unwrap();
                }
                Subject::Valid => {
                    write_session_metrics(
                        &corpus,
                        "b-subject",
                        &base_session("mid", TerminalOutcome::Complete, 100),
                    );
                }
            }

            let report = render_corpus_report(&corpus)
                .unwrap_or_else(|error| panic!("{name}: unusable sessions never abort: {error}"));
            let expected_first_line =
                format!("{expected_runs} runs analyzed, {expected_skipped} metrics files skipped");
            assert_eq!(
                report.lines().next(),
                Some(expected_first_line.as_str()),
                "{name}: expected the first physical line to be {expected_first_line:?}: {report}"
            );
            let expected_elapsed = format!("- Total elapsed: {} ms", expected_runs * 100);
            assert!(
                has_line(&report, &expected_elapsed),
                "{name}: only usable sessions contribute elapsed time: {report}"
            );
            assert!(
                report_section(&report, "## Mode Summary").contains("| mid |"),
                "{name}: the valid session still contributes a mode row"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: several real persisted sessions aggregate
    /// with independently calculated totals, fixed section order, lexical map
    /// ordering and exactly one final newline.
    #[test]
    fn when_metrics_are_reported_given_multiple_sessions_then_aggregates_deterministically() {
        let root = scratch_dir("corpus-multi");
        let corpus = root.join("corpus");
        write_session_metrics(&corpus, "a-first", &first_corpus_session());
        write_session_metrics(&corpus, "b-second", &second_corpus_session());
        write_session_metrics(&corpus, "c-hybrid", &hybrid_corpus_session());

        let report = render_corpus_report(&corpus).expect("the corpus should render");

        assert_eq!(
            report.lines().next(),
            Some("3 runs analyzed, 0 metrics files skipped"),
            "the first physical line reports the analyzed and skipped counts: {report}"
        );
        assert_section_order(&report);

        let modes = report_section(&report, "## Mode Summary");
        assert!(modes.contains("| hybrid | 1 | 1 | 100.0% |"), "{modes}");
        assert!(modes.contains("| mid | 2 | 1 | 50.0% |"), "{modes}");
        assert!(
            modes.find("| hybrid |").unwrap() < modes.find("| mid |").unwrap(),
            "mode rows are lexically ordered: {modes}"
        );

        let cost = report_section(&report, "## Elapsed & Cost");
        for line in [
            "- Total elapsed: 1750 ms",
            "- Mean elapsed per analyzed run: 583.3 ms",
            "- Mean elapsed per completed run: 625.0 ms",
            "- Priced runs: 2",
            "- Estimated cost: $3.000000",
            "- Mean cost per completed ticket: $1.500000",
        ] {
            assert!(has_line(cost, line), "expected {line:?} in: {cost}");
        }

        let outcomes = report_section(&report, "## Terminal Outcomes");
        assert!(outcomes.contains("| complete | 2 |"), "{outcomes}");
        assert!(outcomes.contains("| retry: review | 1 |"), "{outcomes}");
        assert!(
            outcomes.find("| complete |").unwrap() < outcomes.find("| retry: review |").unwrap(),
            "terminal outcomes are lexically ordered: {outcomes}"
        );

        let roles = report_section(&report, "## Provider Roles");
        for row in [
            "| giga | 1 | 3 | 2 | 0 | 1000 | 250 | 100 | 0 | 25.0% | $1.000000 |",
            "| mid | 3 | 6 | 7 | 2 | 200 | 100 | 20 | 5 | 50.0% | $1.500000 |",
            "| smoll | 1 | 1 | 1 | 0 | 50 | 0 | 10 | 0 | 0.0% | $0.500000 |",
        ] {
            assert!(roles.contains(row), "expected role row {row:?} in: {roles}");
        }
        assert!(
            roles.find("| giga |").unwrap() < roles.find("| mid |").unwrap()
                && roles.find("| mid |").unwrap() < roles.find("| smoll |").unwrap(),
            "provider-role rows are lexically ordered: {roles}"
        );

        let funnel = report_section(&report, "## Queue Funnel");
        for line in [
            "- Ticket records: 4",
            "- Attempts: 6",
            "- First-pass completions: 1",
            "- Retried tickets: 2",
            "- Rescued tickets: 1",
            "- First-attempt failures: 3",
            "- Escalations: 1",
            "- Rescued escalations: 1",
        ] {
            assert!(has_line(funnel, line), "expected {line:?} in: {funnel}");
        }

        let triage = report_section(&report, "## Triage & Fresh-Session Retries");
        for line in [
            "- Triage runs: 1",
            "- Triage succeeded: 1",
            "- Triage retried: 0",
            "- Drafts: 3",
            "- Ready: 2",
            "- Done: 1",
            "- Blocked: 0",
            "- Queue authorized: 1",
            "- Queue unauthorized: 0",
        ] {
            assert!(has_line(triage, line), "expected {line:?} in: {triage}");
        }
        for row in [
            "| spec | 1 | 1 | 1 | 1 |",
            "| tickets | 1 | 0 | 1 | 0 |",
            "| triage | 1 | 0 | 1 | 0 |",
            "| review 1 | 2 | 1 | 2 | 1 |",
            "| review 2 | 1 | 0 | 0 | 0 |",
        ] {
            assert!(has_line(triage, row), "expected row {row:?} in: {triage}");
        }
        assert!(
            triage.find("| spec |").unwrap() < triage.find("| tickets |").unwrap()
                && triage.find("| tickets |").unwrap() < triage.find("| triage |").unwrap()
                && triage.find("| triage |").unwrap() < triage.find("| review 1 |").unwrap(),
            "fresh-session retry rows use the declared order: {triage}"
        );

        let gate = report_section(&report, "## Transition Gate");
        for line in [
            "- Gate runs: 3",
            "- Gate failures: 1",
            "- Gate elapsed: 400 ms",
        ] {
            assert!(has_line(gate, line), "expected {line:?} in: {gate}");
        }

        let review_summary = report_section(&report, "## Review & Summary");
        for line in [
            "- Review rounds: 3",
            "- Review stalls: 1",
            "- Summary runs: 1",
            "- Summaries accepted: 1",
            "| circuit_broken | 1 |",
            "| fixes_queued | 1 |",
            "| passed | 1 |",
            "| accepted | 1 |",
            "| markdown_fence | 1 |",
        ] {
            assert!(
                has_line(review_summary, line),
                "expected {line:?} in: {review_summary}"
            );
        }
        assert!(
            review_summary.find("| circuit_broken |").unwrap()
                < review_summary.find("| fixes_queued |").unwrap()
                && review_summary.find("| fixes_queued |").unwrap()
                    < review_summary.find("| passed |").unwrap(),
            "review outcome rows are lexically ordered: {review_summary}"
        );

        let friction = report_section(&report, "## Queue Loop & Tool Friction");
        for line in [
            "- Bash calls: 3",
            "- Bash failures: 1",
            "- Bash timeouts: 0",
            "- Bash output spills: 1",
            "- Script calls: 5",
            "- Script failures: 1",
            "- Script timeouts: 1",
            "- Rejected control calls: 1",
            "- Rejected tool calls: 1",
            "- Tier 1 compactions: 3",
            "- Tier 2 summaries: 1",
            "- Tier 2 summary failures: 1",
            "- Overflow recoveries: 1",
            "- Truncation recoveries: 1",
            "- Repeated-turn warnings: 3",
            "- Repeated-turn aborts: 1",
            "- Loop elapsed: 300 ms",
        ] {
            assert!(has_line(friction, line), "expected {line:?} in: {friction}");
        }

        assert!(report.ends_with('\n'), "the report ends with a newline");
        assert!(
            !report.ends_with("\n\n"),
            "the report ends with exactly one newline"
        );
        for volatile in ["/tmp", "ejaj-metrics-test", "timestamp", "sk-"] {
            assert!(
                !report.contains(volatile),
                "the report must not leak volatile data such as {volatile}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior and edge-case table: every queue record counts
    /// once even when its ticket id repeats across rounds, and the funnel uses
    /// the exact attempt, rescue, failure and escalation rules.
    #[test]
    fn when_metrics_are_reported_given_ticket_attempts_and_outcomes_then_applies_exact_funnel_rules()
     {
        let root = scratch_dir("corpus-funnel-rules");
        let corpus = root.join("corpus");
        let mut metrics = base_session("mid", TerminalOutcome::Complete, 100);
        metrics.queue_rounds = vec![
            queue_round_record(
                1,
                vec![
                    ticket_record(
                        "r-a",
                        1,
                        TicketStatusTag::Completed,
                        Some(AttemptOutcomeTag::Complete),
                        false,
                    ),
                    ticket_record(
                        "r-b",
                        2,
                        TicketStatusTag::Completed,
                        Some(AttemptOutcomeTag::TurnEnd),
                        false,
                    ),
                    ticket_record(
                        "r-c",
                        3,
                        TicketStatusTag::Completed,
                        Some(AttemptOutcomeTag::TurnEnd),
                        false,
                    ),
                    ticket_record(
                        "r-d",
                        1,
                        TicketStatusTag::Failed,
                        Some(AttemptOutcomeTag::FailedApi),
                        false,
                    ),
                ],
            ),
            queue_round_record(
                2,
                vec![
                    ticket_record("r-a", 1, TicketStatusTag::Failed, None, false),
                    ticket_record("r-f", 0, TicketStatusTag::Completed, None, false),
                    ticket_record("r-g", 1, TicketStatusTag::Failed, None, false),
                    ticket_record("r-h", 2, TicketStatusTag::Failed, None, false),
                    ticket_record(
                        "r-i",
                        2,
                        TicketStatusTag::Completed,
                        Some(AttemptOutcomeTag::Complete),
                        true,
                    ),
                    ticket_record(
                        "r-j",
                        3,
                        TicketStatusTag::Failed,
                        Some(AttemptOutcomeTag::FailedMalformed),
                        true,
                    ),
                    ticket_record(
                        "r-k",
                        3,
                        TicketStatusTag::Completed,
                        Some(AttemptOutcomeTag::FailedStepLimit),
                        true,
                    ),
                ],
            ),
        ];
        write_session_metrics(&corpus, "a-run", &metrics);

        let report = render_corpus_report(&corpus).expect("the corpus should render");
        let funnel = report_section(&report, "## Queue Funnel");
        for line in [
            "- Ticket records: 11",
            "- Attempts: 19",
            "- First-pass completions: 1",
            "- Retried tickets: 6",
            "- Rescued tickets: 2",
            "- First-attempt failures: 9",
            "- Escalations: 3",
            "- Rescued escalations: 2",
            "| complete | 1 |",
            "| failed_api | 1 |",
            "| failed_malformed | 1 |",
            "| failed_step_limit | 1 |",
            "| turn_end | 2 |",
            "| unknown | 3 |",
        ] {
            assert!(has_line(funnel, line), "expected {line:?} in: {funnel}");
        }
        let categories = [
            "complete",
            "failed_api",
            "failed_malformed",
            "failed_step_limit",
            "turn_end",
            "unknown",
        ];
        let mut previous = None;
        for category in categories {
            let needle = format!("| {category} |");
            let index = funnel
                .find(&needle)
                .unwrap_or_else(|| panic!("missing category {category}: {funnel}"));
            if let Some(previous) = previous {
                assert!(
                    index > previous,
                    "categories are lexically ordered: {funnel}"
                );
            }
            previous = Some(index);
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: fresh-session retry rows cover spec, tickets,
    /// triage and every observed review round, with reached, retried, succeeded
    /// and post-retry success counts from real persisted run metrics.
    #[test]
    fn when_metrics_are_reported_given_fresh_session_retries_then_reports_each_reached_pass_and_outcome()
     {
        let root = scratch_dir("corpus-fresh-retries");
        let corpus = root.join("corpus");

        let mut first = base_session("mid", TerminalOutcome::Complete, 10);
        first.spec_pass = Some(PassMetrics {
            retried: true,
            succeeded: true,
            ..PassMetrics::default()
        });
        first.tickets_pass = Some(PassMetrics {
            retried: false,
            succeeded: true,
            ..PassMetrics::default()
        });
        first.triage = Some(TriageMetrics {
            pass: PassMetrics {
                retried: true,
                succeeded: false,
                ..PassMetrics::default()
            },
            ..TriageMetrics::default()
        });
        first.review_rounds = vec![
            review_round_record(1, ReviewRoundOutcome::Passed, true, true),
            review_round_record(2, ReviewRoundOutcome::FixesQueued, false, true),
        ];
        write_session_metrics(&corpus, "a-first", &first);

        let mut second = base_session("mid", TerminalOutcome::Complete, 10);
        second.tickets_pass = Some(PassMetrics {
            retried: true,
            succeeded: false,
            ..PassMetrics::default()
        });
        second.review_rounds = vec![
            review_round_record(1, ReviewRoundOutcome::TurnEnd, true, false),
            review_round_record(3, ReviewRoundOutcome::Passed, false, true),
        ];
        write_session_metrics(&corpus, "b-second", &second);

        let report = render_corpus_report(&corpus).expect("the corpus should render");
        let section = report_section(&report, "## Triage & Fresh-Session Retries");
        for row in [
            "| spec | 1 | 1 | 1 | 1 |",
            "| tickets | 2 | 1 | 1 | 0 |",
            "| triage | 1 | 1 | 0 | 0 |",
            "| review 1 | 2 | 2 | 1 | 1 |",
            "| review 2 | 1 | 0 | 1 | 0 |",
            "| review 3 | 1 | 0 | 1 | 0 |",
        ] {
            assert!(has_line(section, row), "expected row {row:?} in: {section}");
        }
        let order = [
            "| spec |",
            "| tickets |",
            "| triage |",
            "| review 1 |",
            "| review 2 |",
            "| review 3 |",
        ];
        let mut previous = None;
        for needle in order {
            let index = section
                .find(needle)
                .unwrap_or_else(|| panic!("missing row {needle}: {section}"));
            if let Some(previous) = previous {
                assert!(index > previous, "rows use the declared order: {section}");
            }
            previous = Some(index);
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: triage pass outcomes aggregate by their
    /// stable persisted labels alongside the existing triage totals and
    /// fresh-session retry rows.
    #[test]
    fn when_metrics_are_reported_given_triage_pass_outcomes_then_aggregates_stable_labels() {
        let root = scratch_dir("corpus-triage-outcomes");
        let corpus = root.join("corpus");
        let cases = [
            ("a-handoff", PassOutcome::Handoff, false, true),
            ("b-handoff", PassOutcome::Handoff, false, true),
            ("c-turn-end", PassOutcome::TurnEnd, true, false),
            ("d-api", PassOutcome::FailedApi, false, false),
            ("e-transport", PassOutcome::FailedTransport, false, false),
            ("f-malformed", PassOutcome::FailedMalformed, false, false),
            ("g-step-limit", PassOutcome::FailedStepLimit, false, false),
            (
                "h-context-guard",
                PassOutcome::FailedContextGuard,
                false,
                false,
            ),
        ];
        for (name, outcome, retried, succeeded) in cases {
            let mut metrics = base_session("mid", TerminalOutcome::Complete, 10);
            metrics.triage = Some(TriageMetrics {
                pass: PassMetrics {
                    outcome,
                    retried,
                    succeeded,
                    ..PassMetrics::default()
                },
                ..TriageMetrics::default()
            });
            write_session_metrics(&corpus, name, &metrics);
        }

        let report = render_corpus_report(&corpus).expect("the corpus should render");
        let section = report_section(&report, "## Triage & Fresh-Session Retries");
        for line in [
            "- Triage runs: 8",
            "- Triage succeeded: 2",
            "- Triage retried: 1",
            "| failed_api | 1 |",
            "| failed_context_guard | 1 |",
            "| failed_malformed | 1 |",
            "| failed_step_limit | 1 |",
            "| failed_transport | 1 |",
            "| handoff | 2 |",
            "| turn_end | 1 |",
            "| triage | 8 | 1 | 2 | 0 |",
        ] {
            assert!(has_line(section, line), "expected {line:?} in: {section}");
        }
        let order = [
            "| failed_api |",
            "| failed_context_guard |",
            "| failed_malformed |",
            "| failed_step_limit |",
            "| failed_transport |",
            "| handoff |",
            "| turn_end |",
        ];
        let mut previous = None;
        for needle in order {
            let index = section
                .find(needle)
                .unwrap_or_else(|| panic!("missing triage outcome {needle}: {section}"));
            if let Some(previous) = previous {
                assert!(
                    index > previous,
                    "triage outcome rows are lexically ordered: {section}"
                );
            }
            previous = Some(index);
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a circuit-broken or round-capped review round
    /// is a stalled trip, while ordinary convergence outcomes are not.
    #[test]
    fn when_metrics_are_reported_given_review_round_caps_then_counts_stalls() {
        let root = scratch_dir("corpus-review-stalls");
        let corpus = root.join("corpus");
        let mut metrics = base_session("mid", TerminalOutcome::Retry, 10);
        metrics.review_rounds = vec![
            review_round_record(1, ReviewRoundOutcome::Passed, false, true),
            review_round_record(2, ReviewRoundOutcome::FixesQueued, false, true),
            review_round_record(3, ReviewRoundOutcome::CircuitBroken, false, false),
            review_round_record(4, ReviewRoundOutcome::RoundCapReached, false, false),
        ];
        write_session_metrics(&corpus, "a-run", &metrics);

        let report = render_corpus_report(&corpus).expect("the corpus should render");
        let section = report_section(&report, "## Review & Summary");
        for line in [
            "- Review rounds: 4",
            "- Review stalls: 2",
            "| circuit_broken | 1 |",
            "| fixes_queued | 1 |",
            "| passed | 1 |",
            "| round_cap_reached | 1 |",
        ] {
            assert!(has_line(section, line), "expected {line:?} in: {section}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: summary pass@1 counts only accepted summaries
    /// with exactly one generated candidate, over summaries that generated any
    /// candidate at all.
    #[test]
    fn when_metrics_are_reported_given_summary_candidate_outcomes_then_reports_pass_at_one() {
        let root = scratch_dir("corpus-summary-pass-one");
        let corpus = root.join("corpus");
        let cases = [
            ("a-one-accepted", true, 1),
            ("b-two-accepted", true, 2),
            ("c-one-rejected", false, 1),
            ("d-zero-rejected", false, 0),
        ];
        for (name, accepted, candidates) in cases {
            let mut metrics = base_session("mid", TerminalOutcome::Complete, 10);
            metrics.summary = Some(SummaryMetrics {
                outcome: if accepted {
                    SummaryOutcome::Accepted
                } else {
                    SummaryOutcome::Invalid
                },
                candidates_generated: candidates,
                accepted,
                ..SummaryMetrics::default()
            });
            write_session_metrics(&corpus, name, &metrics);
        }

        let report = render_corpus_report(&corpus).expect("the corpus should render");
        let section = report_section(&report, "## Review & Summary");
        for line in [
            "- Summary runs: 4",
            "- Summaries accepted: 2",
            "- Summary pass@1: 1/3 (33.3%)",
        ] {
            assert!(has_line(section, line), "expected {line:?} in: {section}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior and edge-case table: terminal outcomes retain
    /// persisted detail, and absent or blank detail falls back to the stable
    /// label for that outcome.
    #[test]
    fn when_metrics_are_reported_given_terminal_details_then_uses_stable_labels_and_fallbacks() {
        let root = scratch_dir("corpus-terminal-labels");
        let corpus = root.join("corpus");
        let cases = [
            (
                "a-complete",
                TerminalOutcome::Complete,
                Some("ignored detail"),
            ),
            ("b-retry-detail", TerminalOutcome::Retry, Some("review")),
            ("c-retry-blank", TerminalOutcome::Retry, Some("   ")),
            ("d-write-detail", TerminalOutcome::WriteFailed, Some("spec")),
            ("e-write-absent", TerminalOutcome::WriteFailed, None),
            (
                "f-summary-detail",
                TerminalOutcome::SummaryFailed,
                Some("summary"),
            ),
            ("g-summary-absent", TerminalOutcome::SummaryFailed, None),
            ("h-git-detail", TerminalOutcome::GitFailed, Some("commit")),
            ("i-git-absent", TerminalOutcome::GitFailed, None),
        ];
        for (name, outcome, detail) in cases {
            let mut metrics = base_session("mid", outcome, 1);
            metrics.terminal_detail = detail.map(str::to_string);
            write_session_metrics(&corpus, name, &metrics);
        }

        let report = render_corpus_report(&corpus).expect("the corpus should render");
        let outcomes = report_section(&report, "## Terminal Outcomes");
        for row in [
            "| complete | 1 |",
            "| git_failed: commit | 1 |",
            "| git_failed: unspecified | 1 |",
            "| retry: review | 1 |",
            "| retry: unspecified | 1 |",
            "| summary_failed: summary | 2 |",
            "| write_failed: spec | 1 |",
            "| write_failed: unspecified | 1 |",
        ] {
            assert!(
                outcomes.contains(row),
                "expected row {row:?} in: {outcomes}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: upper-limit elapsed totals and denominators render exact
    /// one-decimal means instead of a lossy floating-point approximation.
    #[test]
    fn when_metrics_are_reported_given_upper_boundary_elapsed_totals_then_renders_accurate_means() {
        let root = scratch_dir("corpus-upper-elapsed");
        let cases = [
            (
                "single",
                vec![(u64::MAX, TerminalOutcome::Complete)],
                "18446744073709551615.0 ms",
                "18446744073709551615.0 ms",
            ),
            (
                "pair",
                vec![
                    (u64::MAX - 1, TerminalOutcome::Complete),
                    (1, TerminalOutcome::Complete),
                ],
                "9223372036854775807.5 ms",
                "9223372036854775807.5 ms",
            ),
            (
                "mixed",
                vec![
                    (u64::MAX - 1, TerminalOutcome::Complete),
                    (1, TerminalOutcome::Complete),
                    (0, TerminalOutcome::Retry),
                ],
                "6148914691236517205.0 ms",
                "9223372036854775807.5 ms",
            ),
            (
                "quartet",
                vec![
                    (u64::MAX, TerminalOutcome::Complete),
                    (0, TerminalOutcome::Complete),
                    (0, TerminalOutcome::Complete),
                    (0, TerminalOutcome::Complete),
                ],
                "4611686018427387903.8 ms",
                "4611686018427387903.8 ms",
            ),
        ];

        for (name, sessions, analyzed_mean, completed_mean) in cases {
            let corpus = root.join(name);
            for (index, (elapsed_ms, outcome)) in sessions.into_iter().enumerate() {
                write_session_metrics(
                    &corpus,
                    &format!("session-{index}"),
                    &base_session("mid", outcome, elapsed_ms),
                );
            }

            let report = render_corpus_report(&corpus)
                .unwrap_or_else(|error| panic!("{name}: the corpus should render: {error}"));
            let cost = report_section(&report, "## Elapsed & Cost");
            for line in [
                "- Total elapsed: 18446744073709551615 ms",
                &format!("- Mean elapsed per analyzed run: {analyzed_mean}"),
                &format!("- Mean elapsed per completed run: {completed_mean}"),
            ] {
                assert!(has_line(cost, line), "{name}: expected {line:?} in: {cost}");
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract and invariant: saturating counters preserve u64::MAX totals,
    /// and every undefined derived value renders as an em dash.
    #[test]
    fn when_metrics_are_reported_given_saturated_counters_and_empty_denominators_then_preserves_totals_and_shows_em_dashes()
     {
        let root = scratch_dir("corpus-saturated");
        let corpus = root.join("corpus");

        let mut heavy = base_session("mid", TerminalOutcome::Retry, u64::MAX);
        heavy.terminal_detail = Some("queue".to_string());
        heavy.provider_roles = vec![provider_role(
            "mid",
            u64::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            [0, 0, 0, 0],
            None,
        )];
        heavy.queue_rounds = vec![queue_round_record(
            1,
            vec![ticket_record(
                "heavy",
                u64::MAX,
                TicketStatusTag::Failed,
                Some(AttemptOutcomeTag::FailedApi),
                false,
            )],
        )];
        heavy.transition_gate = TransitionGateMetrics {
            runs: u64::MAX,
            failures: u64::MAX,
            elapsed_ms: u64::MAX,
        };
        heavy.review_rounds = vec![review_round_record(
            1,
            ReviewRoundOutcome::CircuitBroken,
            false,
            false,
        )];
        write_session_metrics(&corpus, "a-heavy", &heavy);

        let mut extra = base_session("mid", TerminalOutcome::Retry, 5);
        extra.terminal_detail = Some("queue".to_string());
        extra.provider_roles = vec![provider_role("mid", 3, 4, 5, 6, [0, 0, 0, 0], None)];
        extra.queue_rounds = vec![queue_round_record(
            1,
            vec![ticket_record(
                "extra",
                10,
                TicketStatusTag::Failed,
                None,
                false,
            )],
        )];
        extra.transition_gate = TransitionGateMetrics {
            runs: 7,
            failures: 8,
            elapsed_ms: 9,
        };
        extra.review_rounds = vec![review_round_record(
            1,
            ReviewRoundOutcome::Passed,
            false,
            true,
        )];
        write_session_metrics(&corpus, "b-extra", &extra);

        let report = render_corpus_report(&corpus).expect("the saturated corpus should render");

        assert!(has_line(
            &report,
            "2 runs analyzed, 0 metrics files skipped"
        ));
        assert!(has_line(&report, "| mid | 2 | 0 | 0.0% |"));
        for line in [
            "- Total elapsed: 18446744073709551615 ms",
            "- Mean elapsed per analyzed run: 9223372036854775807.5 ms",
            "- Mean elapsed per completed run: —",
            "- Priced runs: 0",
            "- Estimated cost: —",
            "- Mean cost per completed ticket: —",
            "- Attempts: 18446744073709551615",
            "- Retried tickets: 2",
            "- First-attempt failures: 2",
            "- Gate runs: 18446744073709551615",
            "- Gate failures: 18446744073709551615",
            "- Gate elapsed: 18446744073709551615 ms",
            "| mid | 18446744073709551615 | 18446744073709551615 | 18446744073709551615 | 18446744073709551615 | 0 | 0 | 0 | 0 | — | — |",
        ] {
            assert!(has_line(&report, line), "expected {line:?} in: {report}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: a denied corpus root is an error, while a denied session file
    /// is skipped and the readable session is retained. The assertion is only
    /// meaningful on hosts where permissions are reliably enforced.
    #[cfg(unix)]
    #[test]
    fn when_metrics_are_reported_given_denied_corpus_and_session_reads_then_returns_or_skips_as_specified()
     {
        use std::os::unix::fs::PermissionsExt;

        let root = scratch_dir("corpus-permissions");
        let corpus = root.join("corpus");
        write_session_metrics(
            &corpus,
            "b-readable",
            &base_session("mid", TerminalOutcome::Complete, 100),
        );
        let denied_session = corpus.join("a-denied");
        fs::create_dir_all(&denied_session).unwrap();
        fs::write(
            denied_session.join(METRICS_FILE_NAME),
            serde_json::to_vec_pretty(&base_session("hybrid", TerminalOutcome::Complete, 999))
                .unwrap(),
        )
        .unwrap();

        let denied_file = denied_session.join(METRICS_FILE_NAME);
        fs::set_permissions(&denied_file, fs::Permissions::from_mode(0o000)).unwrap();
        let enforced = fs::read(&denied_file).is_err();
        if !enforced {
            fs::set_permissions(&denied_file, fs::Permissions::from_mode(0o644)).unwrap();
            let _ = fs::remove_dir_all(&root);
            return;
        }

        let report = render_corpus_report(&corpus)
            .expect("a denied session file is skipped rather than aborting");
        assert!(
            has_line(&report, "1 runs analyzed, 1 metrics files skipped"),
            "the denied session is skipped and the readable one retained: {report}"
        );
        assert!(
            has_line(&report, "- Total elapsed: 100 ms"),
            "the readable session still contributes: {report}"
        );
        assert!(
            !report.contains("999 ms"),
            "the denied session never contributes: {report}"
        );

        fs::set_permissions(&corpus, fs::Permissions::from_mode(0o000)).unwrap();
        let denied_root = render_corpus_report(&corpus);
        fs::set_permissions(&corpus, fs::Permissions::from_mode(0o755)).unwrap();

        fs::set_permissions(&denied_file, fs::Permissions::from_mode(0o644)).unwrap();
        let _ = fs::remove_dir_all(&root);

        assert!(
            denied_root.is_err(),
            "a corpus-directory read error other than not-found is returned"
        );
    }

    /// Core entry-point behavior: a caller with no path always targets the
    /// working directory's .ejaj corpus, whether or not that directory exists,
    /// because the default resolution never consults the filesystem.
    #[test]
    fn when_target_is_resolved_given_no_path_then_returns_dot_ejaj_corpus() {
        let corpus_present = Path::new(".ejaj").is_dir();
        let target = resolve_diagnose_target(None)
            .expect("the default corpus resolves without a filesystem read");

        assert_eq!(
            target,
            DiagnoseTarget::Corpus(PathBuf::from(".ejaj")),
            "the default target is the .ejaj corpus beneath the working directory \
             (present before the call: {corpus_present})"
        );
        assert_eq!(
            target.path(),
            Path::new(".ejaj"),
            "the accessor returns exactly the unnormalized relative default"
        );
        assert_eq!(
            target.path().as_os_str(),
            std::ffi::OsStr::new(".ejaj"),
            "the default path keeps its literal spelling"
        );
    }

    /// Core entry-point behavior: the accessor hands back exactly the path the
    /// variant holds, with no normalization, joining or separator collapsing.
    #[test]
    fn when_path_is_read_given_either_variant_then_returns_held_path() {
        let unnormalized = "./sessions/../sessions//run-1/";

        let corpus = DiagnoseTarget::Corpus(PathBuf::from(unnormalized));
        let session = DiagnoseTarget::Session(PathBuf::from(unnormalized));

        assert_eq!(
            corpus.path(),
            Path::new(unnormalized),
            "the corpus variant holds its path"
        );
        assert_eq!(
            session.path(),
            Path::new(unnormalized),
            "the session variant holds its path"
        );
        assert_eq!(
            corpus.path().as_os_str(),
            std::ffi::OsStr::new(unnormalized),
            "the corpus variant keeps the redundant components and separators verbatim"
        );
        assert_eq!(
            session.path().as_os_str(),
            std::ffi::OsStr::new(unnormalized),
            "the session variant keeps the redundant components and separators verbatim"
        );
    }

    /// Edge case table: a readable explicit directory is a session for each
    /// marker on its own, and a corpus when it holds none of them -- including
    /// when it holds unrelated entries or session children.
    #[test]
    fn when_target_is_resolved_given_explicit_directory_then_classifies_by_session_marker() {
        let root = scratch_dir("diagnose-classify");

        let expected_markers = [
            METRICS_FILE_NAME,
            "plan.md",
            "spec.md",
            "ticket-triage.md",
            "queue-report.md",
            "review.md",
            "change-summary.md",
            "trajectories",
            "tickets",
            "tools-output",
        ];
        for (index, marker) in expected_markers.into_iter().enumerate() {
            let dir = root.join(format!("session-{index}"));
            fs::create_dir_all(&dir).unwrap();
            if marker.ends_with(".md") || marker == METRICS_FILE_NAME {
                fs::write(dir.join(marker), "handoff").unwrap();
            } else {
                fs::create_dir_all(dir.join(marker)).unwrap();
            }

            let target = resolve_diagnose_target(Some(&dir))
                .unwrap_or_else(|error| panic!("{marker}: a readable directory resolves: {error}"));
            assert_eq!(
                target,
                DiagnoseTarget::Session(dir.clone()),
                "{marker} alone marks the directory as one session"
            );
            assert_eq!(
                target.path().as_os_str(),
                dir.as_os_str(),
                "{marker}: the session target holds the exact explicit path"
            );
        }

        // Presence alone decides: a directory marker that only exists as a
        // plain file still marks the directory as a session.
        let plain_marker = root.join("session-plain-marker");
        fs::create_dir_all(&plain_marker).unwrap();
        fs::write(plain_marker.join("tickets"), "").unwrap();
        assert_eq!(
            resolve_diagnose_target(Some(&plain_marker)).expect("a present entry resolves"),
            DiagnoseTarget::Session(plain_marker.clone()),
            "an existing marker entry of any kind marks a session"
        );

        // No marker at all: a corpus, even with unrelated entries present and
        // even when its children are themselves sessions.
        let corpus = root.join("corpus");
        fs::create_dir_all(corpus.join("run-1").join("trajectories")).unwrap();
        fs::write(corpus.join("notes.txt"), "not a marker").unwrap();
        let target =
            resolve_diagnose_target(Some(&corpus)).expect("an unmarked directory resolves");
        assert_eq!(
            target,
            DiagnoseTarget::Corpus(corpus.clone()),
            "a directory without any marker is a corpus"
        );
        assert_eq!(
            target.path().as_os_str(),
            corpus.as_os_str(),
            "the corpus target holds the exact explicit path"
        );

        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            resolve_diagnose_target(Some(&empty)).expect("an empty directory resolves"),
            DiagnoseTarget::Corpus(empty.clone()),
            "an empty directory is a corpus"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case: an explicit target that is missing, is a regular file, or is
    /// an unreadable directory returns the underlying read error unchanged.
    #[test]
    fn when_target_is_resolved_given_missing_or_file_path_then_returns_read_error() {
        let root = scratch_dir("diagnose-errors");

        let missing = root.join("missing");
        let expected = fs::read_dir(&missing).expect_err("a missing path cannot be listed");
        let error = resolve_diagnose_target(Some(&missing))
            .expect_err("a missing path is not a diagnostic target");
        assert_eq!(
            error.kind(),
            io::ErrorKind::NotFound,
            "a missing path surfaces its own not-found error"
        );
        assert_eq!(
            error.to_string(),
            expected.to_string(),
            "the underlying read error text is returned unchanged"
        );

        let file = root.join("run-1");
        fs::write(&file, "a regular file is not a session directory").unwrap();
        let expected =
            fs::read_dir(&file).expect_err("a regular file cannot be listed as a directory");
        let error = resolve_diagnose_target(Some(&file))
            .expect_err("a regular file is not a diagnostic target");
        assert_eq!(
            error.kind(),
            expected.kind(),
            "a regular file surfaces its own read error kind"
        );
        assert_eq!(
            error.to_string(),
            expected.to_string(),
            "the underlying read error text is returned unchanged"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let denied = root.join("denied");
            fs::create_dir_all(&denied).unwrap();
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
            let enforced = fs::read_dir(&denied).is_err();
            if enforced {
                let expected =
                    fs::read_dir(&denied).expect_err("the denied directory cannot be listed");
                let error = resolve_diagnose_target(Some(&denied))
                    .expect_err("an unreadable directory is not a diagnostic target");
                assert_eq!(
                    error.kind(),
                    expected.kind(),
                    "an unreadable directory surfaces its own read error kind"
                );
                assert_eq!(
                    error.to_string(),
                    expected.to_string(),
                    "the underlying read error text is returned unchanged"
                );
            }
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a readable session with no optional
    /// artifacts still renders a complete, fixed-section digest.
    #[test]
    fn when_digest_is_rendered_given_empty_session_then_returns_noted_sections_with_single_trailing_newline()
     {
        let root = scratch_dir("digest-empty");
        let digest = render_session_digest(&root).expect("an empty session directory is readable");

        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );
        assert_digest_section_order(&digest);
        assert!(has_line(
            report_section(&digest, "## Handoff Artifacts"),
            "- None present."
        ));
        assert!(has_line(
            report_section(&digest, "## Terminal State"),
            "- Terminal state unavailable: metrics.json is absent."
        ));
        assert!(has_line(
            report_section(&digest, "## Queue Status"),
            "- Queue status: absent (tickets/queue-status.json)."
        ));
        for heading in ["## Trajectories", "## Error Samples", "## Spill Inventory"] {
            assert!(
                has_line(report_section(&digest, heading), "- None recorded."),
                "{heading} is noted empty: {digest}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a rich session names the present handoff
    /// artifacts and renders terminal, phase, retry and queue measurements.
    #[test]
    fn when_digest_is_rendered_given_rich_session_then_lists_artifacts_terminal_and_queue_statuses()
    {
        let root = scratch_dir("digest-rich");
        let present_artifacts = [
            "plan.md",
            "spec.md",
            "ticket-triage.md",
            "review.md",
            "change-summary.md",
        ];
        for name in present_artifacts {
            fs::write(root.join(name), "handoff").expect("the handoff artifact should persist");
        }

        let mut metrics = base_session("mid", TerminalOutcome::Retry, 4_321);
        metrics.terminal_detail = Some("review".to_string());
        metrics.spec_pass = Some(PassMetrics {
            elapsed_ms: 11,
            outcome: PassOutcome::Handoff,
            retried: true,
            retry_reason: Some("ended its turn".to_string()),
            succeeded: true,
        });
        metrics.tickets_pass = Some(PassMetrics {
            elapsed_ms: 12,
            outcome: PassOutcome::TurnEnd,
            retried: false,
            retry_reason: None,
            succeeded: false,
        });
        metrics.triage = Some(TriageMetrics {
            pass: PassMetrics {
                elapsed_ms: 13,
                outcome: PassOutcome::FailedApi,
                retried: true,
                retry_reason: Some("transport".to_string()),
                succeeded: false,
            },
            ..TriageMetrics::default()
        });
        metrics.review_rounds = vec![
            ReviewRoundMetrics {
                round: 1,
                outcome: ReviewRoundOutcome::FixesQueued,
                retried: true,
                retry_reason: Some("malformed report".to_string()),
                succeeded: true,
                ..ReviewRoundMetrics::default()
            },
            ReviewRoundMetrics {
                round: 2,
                outcome: ReviewRoundOutcome::Passed,
                retried: false,
                retry_reason: None,
                succeeded: true,
                ..ReviewRoundMetrics::default()
            },
        ];
        metrics.summary = Some(SummaryMetrics {
            outcome: SummaryOutcome::Accepted,
            ..SummaryMetrics::default()
        });
        fs::write(
            root.join(METRICS_FILE_NAME),
            serde_json::to_vec_pretty(&metrics).expect("the run metrics should serialize"),
        )
        .expect("the run metrics should persist");
        write_queue_status(
            &root,
            &serde_json::json!({
                "z9": "completed",
                "a1": "completed",
                "m5": "failed",
                "b2": "pending"
            }),
        );

        let digest = render_session_digest(&root).expect("a rich session directory is readable");
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );
        assert_digest_section_order(&digest);

        let artifacts = report_section(&digest, "## Handoff Artifacts");
        for name in present_artifacts {
            assert!(
                has_line(artifacts, &format!("- {name}")),
                "the digest names the present {name}: {digest}"
            );
        }
        assert!(
            !artifacts.contains("queue-report.md"),
            "an absent handoff artifact is never named as present: {digest}"
        );

        for expected in [
            "- Terminal outcome: retry: review",
            "- Elapsed: 4321 ms",
            "- Spec: handoff (retried=true, succeeded=true, retry reason=ended its turn)",
            "- Tickets: turn_end (retried=false, succeeded=false, retry reason=none)",
            "- Triage: failed_api (retried=true, succeeded=false, retry reason=transport)",
            "- Review round 1: fixes_queued (retried=true, succeeded=true, retry reason=malformed report)",
            "- Review round 2: passed (retried=false, succeeded=true, retry reason=none)",
            "- Summary: accepted",
        ] {
            assert!(
                has_line(&digest, expected),
                "the digest carries '{expected}': {digest}"
            );
        }

        let queue = report_section(&digest, "## Queue Status");
        for expected in [
            "- completed (2): a1, z9",
            "- failed (1): m5",
            "- pending (1): b2",
        ] {
            assert!(
                has_line(queue, expected),
                "the queue section carries '{expected}': {digest}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case table: every metrics disposition other than a usable
    /// version-2 document still leaves the rest of the digest intact.
    #[test]
    fn when_digest_is_rendered_given_absent_or_unusable_metrics_then_notes_terminal_state_without_aborting()
     {
        let root = scratch_dir("digest-metrics-dispositions");
        for (case, expected) in [
            ("absent", "absent"),
            ("malformed", "unusable"),
            ("unsupported", "unusable"),
            ("non-regular", "unusable"),
        ] {
            let session = root.join(case);
            fs::create_dir_all(&session).expect("the session directory should be creatable");
            match case {
                "malformed" => fs::write(session.join(METRICS_FILE_NAME), b"{\"schema_version\":")
                    .expect("the malformed metrics document should persist"),
                "unsupported" => {
                    let mut metrics = base_session("mid", TerminalOutcome::Complete, 100);
                    metrics.schema_version = METRICS_SCHEMA_VERSION + 1;
                    fs::write(
                        session.join(METRICS_FILE_NAME),
                        serde_json::to_vec_pretty(&metrics).expect("the metrics should serialize"),
                    )
                    .expect("the unsupported metrics document should persist");
                }
                "non-regular" => fs::create_dir_all(session.join(METRICS_FILE_NAME))
                    .expect("a non-regular metrics entry should be creatable"),
                _ => {}
            }

            let digest = render_session_digest(&session)
                .unwrap_or_else(|error| panic!("the {case} metrics case must not abort: {error}"));
            let terminal = report_section(&digest, "## Terminal State");
            let expected_line =
                format!("- Terminal state unavailable: metrics.json is {expected}.");
            assert!(
                has_line(terminal, &expected_line),
                "the {case} metrics case is noted as {expected}: {digest}"
            );
            assert_eq!(
                trailing_newline_count(&digest),
                1,
                "the digest still ends with exactly one trailing newline: {digest}"
            );
            assert!(has_line(
                report_section(&digest, "## Handoff Artifacts"),
                "- None present."
            ));
            assert!(has_line(
                report_section(&digest, "## Queue Status"),
                "- Queue status: absent (tickets/queue-status.json)."
            ));
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case table: every queue-status disposition other than a usable
    /// object mapping still leaves the rest of the digest intact.
    #[test]
    fn when_digest_is_rendered_given_unusable_queue_status_then_notes_it_without_aborting() {
        let root = scratch_dir("digest-queue-dispositions");
        for (case, expected) in [
            ("absent", "absent"),
            ("malformed", "unusable"),
            ("wrong-shape", "unusable"),
        ] {
            let session = root.join(case);
            fs::create_dir_all(&session).expect("the session directory should be creatable");
            match case {
                "malformed" => {
                    let tickets = session.join("tickets");
                    fs::create_dir_all(&tickets).expect("the ticket directory should be creatable");
                    fs::write(tickets.join("queue-status.json"), b"{not json")
                        .expect("the malformed queue status should persist");
                }
                "wrong-shape" => {
                    write_queue_status(&session, &serde_json::json!({"t1": 7}));
                }
                _ => {}
            }

            let digest = render_session_digest(&session)
                .unwrap_or_else(|error| panic!("the {case} queue case must not abort: {error}"));
            let queue = report_section(&digest, "## Queue Status");
            let expected_line = format!("- Queue status: {expected} (tickets/queue-status.json).");
            assert!(
                has_line(queue, &expected_line),
                "the {case} queue case is noted as {expected}: {digest}"
            );
            assert_eq!(
                trailing_newline_count(&digest),
                1,
                "the digest still ends with exactly one trailing newline: {digest}"
            );
            assert!(has_line(
                report_section(&digest, "## Terminal State"),
                "- Terminal state unavailable: metrics.json is absent."
            ));
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: a path that is not a directory, or a directory the caller may
    /// not list, returns the underlying read error unchanged.
    #[test]
    fn when_digest_is_rendered_given_file_or_unreadable_session_then_returns_read_error() {
        let root = scratch_dir("digest-read-errors");

        let file = root.join("regular-file");
        fs::write(&file, "a regular file is not a session directory")
            .expect("the regular file should persist");
        let expected = fs::read_dir(&file).expect_err("a regular file cannot be listed");
        let error =
            render_session_digest(&file).expect_err("a regular file is not a session directory");
        assert_eq!(
            error.kind(),
            expected.kind(),
            "a regular file surfaces its own read error kind"
        );
        assert_eq!(
            error.to_string(),
            expected.to_string(),
            "the underlying read error text is returned unchanged"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let denied = root.join("denied");
            fs::create_dir_all(&denied).expect("the denied directory should be creatable");
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o000))
                .expect("the directory permissions should be settable");
            let enforced = fs::read_dir(&denied).is_err();
            if enforced {
                let expected =
                    fs::read_dir(&denied).expect_err("the denied directory cannot be listed");
                let error = render_session_digest(&denied)
                    .expect_err("an unreadable directory is not a session directory");
                assert_eq!(
                    error.kind(),
                    expected.kind(),
                    "an unreadable directory surfaces its own read error kind"
                );
                assert_eq!(
                    error.to_string(),
                    expected.to_string(),
                    "the underlying read error text is returned unchanged"
                );
            }
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o755))
                .expect("the directory permissions should be restorable");
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// The trajectory table header the digest always renders above its rows.
    const TRAJECTORY_HEADER: &str = "| file | phase | role | model | ticket_id | attempt | steps_taken | exit_status | execute_script_failures | bash_failures | bash_output_spills | rejected_control_tool_calls | truncation_recoveries | repeated_tool_warnings | tier1_compactions | tier2_summaries_accepted | tier2_summary_failures |";

    /// Core entry-point behavior: every usable trajectory renders one
    /// deterministic table row, in plain lexical filename order, carrying its
    /// identity, outcome and all nine telemetry counters.
    #[test]
    fn when_digest_is_rendered_given_valid_trajectories_then_lists_rows_in_lexical_order_with_telemetry()
     {
        let root = scratch_dir("digest-trajectory-rows");
        write_session_trajectory(
            &root,
            "c-review.traj.json",
            &serde_json::json!({
                "phase": "review",
                "role": "giga",
                "model": "giga-model",
                "ticket_id": "t3",
                "attempt": 3,
                "steps_taken": 9,
                "exit_status": "step_budget",
                "messages": [],
                "telemetry": {
                    "truncation_recoveries": 21,
                    "repeated_tool_warnings": 22
                }
            }),
        );
        write_session_trajectory(
            &root,
            "a-plan.traj.json",
            &serde_json::json!({
                "phase": "plan",
                "role": "mid",
                "model": "mid-model",
                "ticket_id": "t1",
                "attempt": 1,
                "steps_taken": 4,
                "exit_status": "complete",
                "messages": [],
                "telemetry": {
                    "execute_script_failures": 1,
                    "bash_failures": 2,
                    "bash_output_spills": 3,
                    "rejected_control_tool_calls": 4,
                    "truncation_recoveries": 5,
                    "repeated_tool_warnings": 6,
                    "tier1_compactions": 7,
                    "tier2_summaries_accepted": 8,
                    "tier2_summary_failures": 9
                }
            }),
        );
        write_session_trajectory(
            &root,
            "b-code.traj.json",
            &serde_json::json!({
                "phase": "code",
                "role": "smoll",
                "model": "smoll-model",
                "ticket_id": "t2",
                "attempt": 2,
                "steps_taken": 7,
                "exit_status": "turn_end",
                "messages": [],
                "telemetry": {
                    "bash_output_spills": 11,
                    "tier1_compactions": 12,
                    "tier2_summaries_accepted": 13
                }
            }),
        );

        let digest = render_session_digest(&root).expect("a session with trajectories is readable");
        let trajectories = report_section(&digest, "## Trajectories");

        let plan_row = "| a-plan.traj.json | plan | mid | mid-model | t1 | 1 | 4 | complete | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 |";
        let code_row = "| b-code.traj.json | code | smoll | smoll-model | t2 | 2 | 7 | turn_end | 0 | 0 | 11 | 0 | 0 | 0 | 12 | 13 | 0 |";
        let review_row = "| c-review.traj.json | review | giga | giga-model | t3 | 3 | 9 | step_budget | 0 | 0 | 0 | 0 | 21 | 22 | 0 | 0 | 0 |";

        assert!(
            has_line(trajectories, TRAJECTORY_HEADER),
            "the trajectory table names every column: {digest}"
        );
        for row in [plan_row, code_row, review_row] {
            assert!(
                has_line(trajectories, row),
                "the trajectory table carries '{row}': {digest}"
            );
        }
        let plan_index = trajectories
            .find(plan_row)
            .expect("the plan trajectory row is present");
        let code_index = trajectories
            .find(code_row)
            .expect("the code trajectory row is present");
        let review_index = trajectories
            .find(review_row)
            .expect("the review trajectory row is present");
        assert!(
            plan_index < code_index && code_index < review_index,
            "trajectory rows follow plain lexical filename order: {digest}"
        );
        assert!(
            !trajectories.contains("- None recorded."),
            "a session with usable trajectories never notes the table empty: {digest}"
        );
        assert!(
            !trajectories.contains("Skipped unusable"),
            "a fully usable trajectory table reports no skipped files: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest still ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case table: an absent ticket, attempt, identity or telemetry value
    /// decodes to its empty or zero rendering, and unknown fields are ignored.
    #[test]
    fn when_digest_is_rendered_given_missing_optional_trajectory_fields_then_renders_empty_and_zero_values()
     {
        let root = scratch_dir("digest-trajectory-defaults");
        write_session_trajectory(&root, "empty.traj.json", &serde_json::json!({}));
        write_session_trajectory(
            &root,
            "minimal.traj.json",
            &serde_json::json!({
                "phase": "code",
                "role": "mid",
                "model": "mid-model",
                "steps_taken": 3,
                "exit_status": "turn_end",
                "unknown_future_field": {"nested": [1, 2, 3]}
            }),
        );

        let digest =
            render_session_digest(&root).expect("a session with minimal trajectories is readable");
        let trajectories = report_section(&digest, "## Trajectories");

        assert!(
            has_line(
                trajectories,
                "| empty.traj.json |  |  |  |  |  | 0 |  | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |"
            ),
            "an empty trajectory renders empty identity fields and zero counters: {digest}"
        );
        assert!(
            has_line(
                trajectories,
                "| minimal.traj.json | code | mid | mid-model |  |  | 3 | turn_end | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |"
            ),
            "an absent ticket and attempt render empty while the known fields render: {digest}"
        );
        assert!(
            !trajectories.contains("unknown_future_field"),
            "unknown trajectory fields are ignored: {digest}"
        );
        assert!(
            !trajectories.contains("Skipped unusable"),
            "a decodable trajectory with absent fields is never skipped: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case table: a malformed, wrong-type or unreadable trajectory file is
    /// counted once and reported, while a usable sibling still renders.
    #[test]
    fn when_digest_is_rendered_given_malformed_or_unusable_trajectories_then_counts_skipped_and_keeps_siblings()
     {
        let root = scratch_dir("digest-trajectory-skips");
        write_session_trajectory(
            &root,
            "good.traj.json",
            &serde_json::json!({
                "phase": "code",
                "role": "mid",
                "model": "mid-model",
                "ticket_id": "t7",
                "attempt": 1,
                "steps_taken": 2,
                "exit_status": "complete",
                "messages": []
            }),
        );
        let dir = root.join("trajectories");
        fs::write(dir.join("broken.traj.json"), b"{\"phase\": ")
            .expect("the malformed trajectory should persist");
        fs::write(
            dir.join("wrong-type.traj.json"),
            br#"{"steps_taken": "many"}"#,
        )
        .expect("the wrong-type trajectory should persist");
        fs::create_dir_all(dir.join("unreadable.traj.json"))
            .expect("a non-regular trajectory entry should be creatable");
        fs::write(dir.join("notes.json"), b"not a trajectory at all")
            .expect("a non-trajectory document should persist");

        let digest = render_session_digest(&root)
            .unwrap_or_else(|error| panic!("unusable trajectories must not abort: {error}"));
        let trajectories = report_section(&digest, "## Trajectories");

        assert!(
            has_line(
                trajectories,
                "| good.traj.json | code | mid | mid-model | t7 | 1 | 2 | complete | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |"
            ),
            "the usable sibling still renders its row: {digest}"
        );
        assert!(
            has_line(trajectories, "- Skipped unusable trajectory files: 3."),
            "each unusable trajectory is counted once: {digest}"
        );
        assert_eq!(
            trajectories
                .matches("Skipped unusable trajectory files")
                .count(),
            1,
            "the skipped count is reported exactly once: {digest}"
        );
        assert!(
            !trajectories.contains("broken.traj.json")
                && !trajectories.contains("wrong-type.traj.json")
                && !trajectories.contains("unreadable.traj.json"),
            "an unusable trajectory never renders a row: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract and invariant: only Tool-role messages that start with
    /// [ERROR or Error: after trimming contribute a single-line sample; exact
    /// duplicates collapse in first-occurrence order, at most 20 samples
    /// render, and every sample is truncated to at most 200 UTF-8 bytes.
    #[test]
    fn when_digest_is_rendered_given_tool_error_messages_then_deduplicates_truncates_and_caps_samples()
     {
        let root = scratch_dir("digest-error-samples");
        let long_sample = format!("[ERROR] {}", "é".repeat(120));
        write_session_trajectory(
            &root,
            "a-errors.traj.json",
            &serde_json::json!({
                "phase": "code",
                "role": "mid",
                "model": "mid-model",
                "messages": [
                    {"role": "tool", "content": "[ERROR] bash failed: exit 1"},
                    {"role": "tool", "content": "  Error: script timed out  "},
                    {"role": "tool", "content": "[ERROR] bash failed: exit 1"},
                    {"role": "assistant", "content": "[ERROR] assistant narration"},
                    {"role": "user", "content": "Error: user complaint"},
                    {"role": "system", "content": "[ERROR] system prompt"},
                    {"role": "tool", "content": "all green"},
                    {"role": "tool", "content": "[ERROR] first line\nsecond line"},
                    {"role": "tool", "content": long_sample}
                ]
            }),
        );
        let mut many = Vec::new();
        for index in 1..=25 {
            many.push(serde_json::json!({
                "role": "tool",
                "content": format!("[ERROR] distinct failure {index:02}")
            }));
        }
        write_session_trajectory(
            &root,
            "b-many.traj.json",
            &serde_json::json!({
                "phase": "code",
                "role": "mid",
                "model": "mid-model",
                "messages": many
            }),
        );

        let digest = render_session_digest(&root).expect("a session with errors is readable");
        let errors = report_section(&digest, "## Error Samples");
        let samples: Vec<&str> = errors
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect();

        assert_eq!(
            samples.len(),
            20,
            "no more than 20 deduplicated samples render: {digest}"
        );
        assert_eq!(samples[0], "- [ERROR] bash failed: exit 1");
        assert_eq!(samples[1], "- Error: script timed out");
        assert_eq!(samples[2], "- [ERROR] first line");

        let truncated = samples[3]
            .strip_prefix("- ")
            .expect("a rendered sample carries its bullet");
        assert!(
            truncated.starts_with("[ERROR] é"),
            "the multi-byte sample keeps its prefix: {digest}"
        );
        assert_eq!(
            truncated.len(),
            200,
            "a long multi-byte sample is truncated to exactly 200 bytes: {digest}"
        );
        assert!(
            truncated.chars().count() == 104 && truncated.ends_with('é'),
            "the cut lands on a character boundary instead of splitting é: {digest}"
        );
        assert_eq!(samples[19], "- [ERROR] distinct failure 16");

        for excluded in [
            "assistant narration",
            "user complaint",
            "system prompt",
            "all green",
            "second line",
        ] {
            assert!(
                !errors.contains(excluded),
                "a non-contributing message never becomes a sample: {digest}"
            );
        }
        assert_eq!(
            errors.matches("bash failed: exit 1").count(),
            1,
            "a duplicated failure text appears once: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: every regular spill log renders its filename,
    /// exact byte size and originating command in plain lexical filename order.
    #[test]
    fn when_digest_is_rendered_given_spill_logs_then_lists_sizes_and_originating_commands_in_lexical_order()
     {
        let root = scratch_dir("digest-spill-inventory");
        write_spill_log(&root, "b-second.log", "bash verify.sh", b"failed\n");
        write_spill_log(&root, "c-third.log", "git status --short", b"?? x\n");
        write_spill_log(&root, "a-first.log", "cargo test metrics", b"ok\n");

        let digest = render_session_digest(&root).expect("a session with spill logs is readable");
        let spills = report_section(&digest, "## Spill Inventory");

        let first = "- a-first.log (40 bytes): cargo test metrics";
        let second = "- b-second.log (40 bytes): bash verify.sh";
        let third = "- c-third.log (42 bytes): git status --short";
        for row in [first, second, third] {
            assert!(
                has_line(spills, row),
                "the spill inventory carries '{row}': {digest}"
            );
        }
        let first_index = spills
            .find(first)
            .expect("the first spill entry is present");
        let second_index = spills
            .find(second)
            .expect("the second spill entry is present");
        let third_index = spills
            .find(third)
            .expect("the third spill entry is present");
        assert!(
            first_index < second_index && second_index < third_index,
            "spill entries follow plain lexical filename order: {digest}"
        );
        assert!(
            !spills.contains("- None recorded."),
            "a session with spill logs never notes the section empty: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case table: a missing or empty spill directory is noted empty, a
    /// headerless or truncated log is listed by name and size only, and a
    /// non-regular entry is never listed as a spill file.
    #[test]
    fn when_digest_is_rendered_given_missing_or_headerless_spills_then_notes_empty_or_lists_without_command()
     {
        let root = scratch_dir("digest-spill-edge");
        for case in ["missing", "empty"] {
            let session = root.join(case);
            fs::create_dir_all(&session).expect("the session directory should be creatable");
            if case == "empty" {
                fs::create_dir_all(session.join("tools-output"))
                    .expect("the empty spill directory should be creatable");
            }
            let digest = render_session_digest(&session)
                .unwrap_or_else(|error| panic!("the {case} spill case must not abort: {error}"));
            let spills = report_section(&digest, "## Spill Inventory");
            assert!(
                has_line(spills, "- None recorded."),
                "the {case} spill directory is noted empty: {digest}"
            );
            assert!(
                !spills.contains("bytes)"),
                "the {case} spill directory lists no entries: {digest}"
            );
        }

        let session = root.join("headerless");
        fs::create_dir_all(session.join("tools-output").join("nested"))
            .expect("the non-regular spill entry should be creatable");
        fs::write(
            session.join("tools-output").join("a-headerless.log"),
            b"raw output only",
        )
        .expect("the headerless spill log should persist");
        fs::write(
            session.join("tools-output").join("b-truncated.log"),
            b"Command:\ncargo test\n",
        )
        .expect("the truncated spill log should persist");
        let good_size = write_spill_log(&session, "c-good.log", "echo hello", b"hello\n");
        assert_eq!(good_size, 35, "the known good spill log is 35 bytes");

        let digest = render_session_digest(&session)
            .unwrap_or_else(|error| panic!("headerless spills must not abort: {error}"));
        let spills = report_section(&digest, "## Spill Inventory");
        for row in [
            "- a-headerless.log (15 bytes)",
            "- b-truncated.log (20 bytes)",
            "- c-good.log (35 bytes): echo hello",
        ] {
            assert!(
                has_line(spills, row),
                "the spill inventory carries '{row}': {digest}"
            );
        }
        assert!(
            !spills.contains("cargo test"),
            "a truncated header contributes no command: {digest}"
        );
        assert!(
            !spills.contains("nested"),
            "a non-regular spill entry is never listed: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract and invariant: a complete session renders every fixed section
    /// in its declared order and ends with exactly one trailing newline.
    #[test]
    fn when_digest_is_rendered_given_complete_session_then_preserves_section_order_and_single_trailing_newline()
     {
        let root = scratch_dir("digest-complete");
        for name in [
            "plan.md",
            "spec.md",
            "ticket-triage.md",
            "queue-report.md",
            "review.md",
            "change-summary.md",
        ] {
            fs::write(root.join(name), "handoff").expect("the handoff artifact should persist");
        }
        let metrics = base_session("mid", TerminalOutcome::Complete, 1_234);
        fs::write(
            root.join(METRICS_FILE_NAME),
            serde_json::to_vec_pretty(&metrics).expect("the run metrics should serialize"),
        )
        .expect("the run metrics should persist");
        write_queue_status(
            &root,
            &serde_json::json!({"t1": "completed", "t2": "failed"}),
        );
        write_session_trajectory(
            &root,
            "a-code.traj.json",
            &serde_json::json!({
                "phase": "code",
                "role": "mid",
                "model": "mid-model",
                "ticket_id": "t1",
                "attempt": 1,
                "steps_taken": 5,
                "exit_status": "complete",
                "messages": [
                    {"role": "tool", "content": "[ERROR] bash failed: exit 7"}
                ]
            }),
        );
        write_spill_log(&root, "step-1-call-1.log", "cargo test", b"green\n");

        let digest = render_session_digest(&root).expect("a complete session is readable");

        assert!(
            digest.starts_with("# Session Digest\n"),
            "the digest begins with its document heading: {digest}"
        );
        assert_digest_section_order(&digest);
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "a complete digest ends with exactly one trailing newline: {digest}"
        );
        for heading in DIGEST_SECTIONS {
            assert!(
                !report_section(&digest, heading).contains("- None recorded."),
                "the complete session fills {heading}: {digest}"
            );
        }
        assert!(
            has_line(
                report_section(&digest, "## Spill Inventory"),
                "- step-1-call-1.log (35 bytes): cargo test"
            ),
            "the complete session inventories its spill log: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a session target renders exactly the single
    /// session digest, with no corpus document wrapped around it.
    #[test]
    fn when_diagnostic_digest_given_readable_session_then_returns_single_session_digest_byte_for_byte()
     {
        let root = scratch_dir("diagnose-digest-session");
        let metrics = base_session("implement", TerminalOutcome::Complete, 1_500);
        write_session_metrics(&root, "one", &metrics);
        let session = root.join("one");
        fs::write(session.join("plan.md"), "# Plan\n").expect("the plan should persist");

        let digest = render_diagnostic_digest(&DiagnoseTarget::Session(session.clone()))
            .expect("a readable session directory renders");
        let expected = render_session_digest(&session).expect("the session digest renders");

        assert_eq!(
            digest, expected,
            "the diagnostic digest is the session digest byte for byte"
        );
        assert!(
            digest.starts_with("# Session Digest\n"),
            "the digest begins with its own document heading: {digest}"
        );
        assert!(
            !digest.starts_with("# ejaj Execution Metrics"),
            "no corpus report prefix is prepended: {digest}"
        );
        assert!(
            !digest.contains("Recent & Incomplete Sessions"),
            "no corpus table is appended: {digest}"
        );
        assert!(
            !digest.contains("# ejaj Execution Metrics"),
            "no corpus report document appears at all: {digest}"
        );
        assert_digest_section_order(&digest);
        assert!(has_line(
            report_section(&digest, "## Handoff Artifacts"),
            "- plan.md"
        ));
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case: a session target that is not a readable directory returns the
    /// session digest's own error instead of any fallback document.
    #[test]
    fn when_diagnostic_digest_given_non_directory_session_then_propagates_session_digest_error_unchanged()
     {
        let root = scratch_dir("diagnose-digest-error");
        let file = root.join("not-a-directory.md");
        fs::write(&file, "# not a session\n").expect("the regular file should persist");
        let missing = root.join("missing-session");

        for path in [&file, &missing] {
            let expected = render_session_digest(path)
                .expect_err("a non-directory session has no digest to render");
            let error = render_diagnostic_digest(&DiagnoseTarget::Session(path.clone()))
                .expect_err("a non-directory session has no diagnostic digest");

            assert_eq!(
                error.kind(),
                expected.kind(),
                "the session digest's error kind is propagated unchanged"
            );
            assert_eq!(
                error.to_string(),
                expected.to_string(),
                "the session digest's error text is propagated unchanged"
            );
        }

        let missing_error = render_diagnostic_digest(&DiagnoseTarget::Session(missing.clone()))
            .expect_err("a missing session has no diagnostic digest");
        assert_eq!(
            missing_error.kind(),
            io::ErrorKind::NotFound,
            "a missing session reports the missing path itself"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a missing corpus directory renders the
    /// valid zero-run report followed by the zero-session note, with no
    /// session expansion and exactly one trailing newline.
    #[test]
    fn when_diagnostic_digest_given_missing_corpus_then_returns_zero_run_report_with_no_sessions_note()
     {
        let root = scratch_dir("diagnose-digest-missing-corpus");
        let corpus = root.join("absent");

        let report = render_corpus_report(&corpus)
            .expect("a missing corpus renders the valid zero-run report");
        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("a missing corpus still renders a diagnostic digest");

        assert!(
            digest.starts_with(&report),
            "the digest starts with the exact corpus report: {digest}"
        );
        assert_eq!(
            &digest[report.len()..],
            "\n## Recent & Incomplete Sessions\n\n- No sessions found.\n",
            "the digest appends exactly the zero-session section: {digest}"
        );
        assert!(
            has_line(&digest, "## Recent & Incomplete Sessions"),
            "the recent-sessions heading is present: {digest}"
        );
        assert!(
            has_line(&digest, "- No sessions found."),
            "the single zero-session line is present: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );
        assert!(
            !digest.contains("# Session Digest"),
            "a zero-session corpus expands no session digest: {digest}"
        );
        assert!(
            !digest.contains("## Handoff Artifacts"),
            "a zero-session corpus expands no session sections: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case: an existing corpus directory with no direct child
    /// directories renders the same zero-session note as a missing corpus.
    #[test]
    fn when_diagnostic_digest_given_empty_corpus_then_returns_same_zero_session_note() {
        let root = scratch_dir("diagnose-digest-empty-corpus");
        let corpus = root.join("empty");
        fs::create_dir_all(&corpus).expect("the empty corpus should be creatable");
        fs::write(corpus.join("notes.md"), "not a session\n")
            .expect("the regular file should persist");
        let missing = root.join("absent");

        let empty_report = render_corpus_report(&corpus)
            .expect("an empty corpus renders the valid zero-run report");
        let missing_report = render_corpus_report(&missing)
            .expect("a missing corpus renders the valid zero-run report");
        assert_eq!(
            empty_report, missing_report,
            "an empty and a missing corpus share the same zero-run report"
        );

        let empty_digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("an empty corpus renders a diagnostic digest");
        let missing_digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(missing.clone()))
            .expect("a missing corpus renders a diagnostic digest");
        assert_eq!(
            empty_digest, missing_digest,
            "an empty corpus and a missing corpus render the same digest"
        );
        assert!(
            empty_digest.starts_with(&empty_report),
            "the digest starts with the exact corpus report: {empty_digest}"
        );
        assert_eq!(
            &empty_digest[empty_report.len()..],
            "\n## Recent & Incomplete Sessions\n\n- No sessions found.\n",
            "the digest appends exactly the zero-session section: {empty_digest}"
        );
        assert!(
            has_line(&empty_digest, "## Recent & Incomplete Sessions"),
            "the recent-sessions heading is present: {empty_digest}"
        );
        assert!(
            has_line(&empty_digest, "- No sessions found."),
            "the single zero-session line is present: {empty_digest}"
        );
        assert_eq!(
            trailing_newline_count(&empty_digest),
            1,
            "the digest ends with exactly one trailing newline: {empty_digest}"
        );
        assert!(
            !empty_digest.contains("# Session Digest"),
            "an empty corpus expands no session digest: {empty_digest}"
        );
        assert!(
            !empty_digest.contains("## Handoff Artifacts"),
            "an empty corpus expands no session sections: {empty_digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a corpus with one run per session renders
    /// the sessions in ascending lexical order, each with its own outcome and
    /// independently computed steps, tool-failure and compaction totals.
    #[test]
    fn when_diagnostic_digest_given_small_corpus_then_lists_sessions_in_lexicographic_order_with_aggregates()
     {
        let root = scratch_dir("diagnose-table-small");
        let corpus = root.join("corpus");
        fs::create_dir_all(&corpus).expect("the corpus should be creatable");

        write_session_metrics(
            &corpus,
            "a-run",
            &base_session("mid", TerminalOutcome::Complete, 10),
        );
        write_session_trajectory(
            &corpus.join("a-run"),
            "first.traj.json",
            &aggregate_trajectory(10, 1, 2, 3, 4, 5),
        );
        write_session_trajectory(
            &corpus.join("a-run"),
            "second.traj.json",
            &aggregate_trajectory(20, 2, 3, 4, 5, 6),
        );

        let mut retried = base_session("mid", TerminalOutcome::Retry, 10);
        retried.terminal_detail = Some("review".to_string());
        write_session_metrics(&corpus, "b-run", &retried);
        write_session_trajectory(
            &corpus.join("b-run"),
            "only.traj.json",
            &aggregate_trajectory(7, 0, 1, 0, 2, 0),
        );

        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("a corpus with sessions renders");
        let table = table_section(&digest);

        assert_eq!(
            table,
            concat!(
                "## Recent & Incomplete Sessions\n",
                "\n",
                "| Session | Outcome | Steps | Tool Failures | Compactions |\n",
                "| --- | --- | --- | --- | --- |\n",
                "| a-run | complete | 30 | 15 | 20 |\n",
                "| b-run | retry: review | 7 | 1 | 2 |\n",
            ),
            "the table lists both sessions in lexical order with their aggregates: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: the fifteen lexicographically greatest sessions are
    /// always listed, and every older incomplete session joins them, while an
    /// older complete session is excluded and absent or unusable metrics never
    /// abort the table.
    #[test]
    fn when_diagnostic_digest_given_large_mixed_corpus_then_includes_only_newest_fifteen_plus_older_incomplete()
     {
        let root = scratch_dir("diagnose-table-large");
        let corpus = root.join("corpus");
        fs::create_dir_all(&corpus).expect("the corpus should be creatable");

        write_session_metrics(
            &corpus,
            "00-complete",
            &base_session("mid", TerminalOutcome::Complete, 10),
        );

        fs::create_dir_all(corpus.join("01-absent")).expect("the absent session should exist");

        let malformed = corpus.join("02-malformed");
        fs::create_dir_all(&malformed).expect("the malformed session should exist");
        fs::write(malformed.join(METRICS_FILE_NAME), b"{\"schema_version\": ")
            .expect("the malformed metrics should persist");

        let mut wrong_schema = base_session("mid", TerminalOutcome::Complete, 10);
        wrong_schema.schema_version = METRICS_SCHEMA_VERSION - 1;
        write_session_metrics(&corpus, "03-wrong-schema", &wrong_schema);

        let non_regular = corpus.join("04-non-regular");
        fs::create_dir_all(non_regular.join(METRICS_FILE_NAME))
            .expect("a non-regular metrics entry should be creatable");

        let mut retried = base_session("mid", TerminalOutcome::Retry, 10);
        retried.terminal_detail = Some("review".to_string());
        write_session_metrics(&corpus, "05-retry", &retried);
        write_session_metrics(
            &corpus,
            "06-write-failed",
            &base_session("mid", TerminalOutcome::WriteFailed, 10),
        );

        for index in 0..15 {
            write_session_metrics(
                &corpus,
                &format!("10-newest-{index:02}"),
                &base_session("mid", TerminalOutcome::Complete, 10),
            );
        }
        write_session_trajectory(
            &corpus.join("10-newest-14"),
            "only.traj.json",
            &aggregate_trajectory(9, 1, 2, 3, 4, 5),
        );

        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("mixed metrics dispositions never abort the table");
        let table = table_section(&digest);
        let rows: Vec<&str> = table
            .lines()
            .filter(|line| {
                line.starts_with("| ")
                    && !line.starts_with("| Session")
                    && !line.starts_with("| ---")
            })
            .collect();
        let names: Vec<String> = rows
            .iter()
            .map(|row| {
                row.split('|')
                    .nth(1)
                    .expect("a table row has a session cell")
                    .trim()
                    .to_string()
            })
            .collect();

        let mut expected_names: Vec<String> = vec![
            "01-absent",
            "02-malformed",
            "03-wrong-schema",
            "04-non-regular",
            "05-retry",
            "06-write-failed",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        for index in 0..15 {
            expected_names.push(format!("10-newest-{index:02}"));
        }

        assert_eq!(
            names, expected_names,
            "only the fifteen newest plus every older incomplete session render in order: {digest}"
        );
        assert!(
            !table.contains("00-complete"),
            "an older complete session is excluded: {digest}"
        );
        assert!(has_line(table, "| 01-absent | absent | 0 | 0 | 0 |"));
        assert!(has_line(table, "| 02-malformed | unusable | 0 | 0 | 0 |"));
        assert!(has_line(
            table,
            "| 03-wrong-schema | unusable | 0 | 0 | 0 |"
        ));
        assert!(has_line(table, "| 04-non-regular | unusable | 0 | 0 | 0 |"));
        assert!(has_line(table, "| 05-retry | retry: review | 0 | 0 | 0 |"));
        assert!(has_line(
            table,
            "| 06-write-failed | write_failed: unspecified | 0 | 0 | 0 |"
        ));
        assert!(has_line(table, "| 10-newest-14 | complete | 9 | 6 | 9 |"));

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: malformed and non-regular trajectory entries are
    /// skipped without aborting, a session with no usable records reports
    /// zeroes, and a session with no trajectories directory does the same.
    #[test]
    fn when_diagnostic_digest_given_malformed_trajectories_then_skips_them_without_aborting() {
        let root = scratch_dir("diagnose-table-trajectories");
        let corpus = root.join("corpus");
        fs::create_dir_all(&corpus).expect("the corpus should be creatable");

        write_session_metrics(
            &corpus,
            "aa-mixed",
            &base_session("mid", TerminalOutcome::Complete, 10),
        );
        write_session_trajectory(
            &corpus.join("aa-mixed"),
            "a-usable.traj.json",
            &aggregate_trajectory(5, 1, 1, 1, 1, 1),
        );
        let trajectories = corpus.join("aa-mixed").join("trajectories");
        fs::write(
            trajectories.join("b-malformed.traj.json"),
            b"{\"steps_taken\": ",
        )
        .expect("the malformed trajectory should persist");
        fs::create_dir_all(trajectories.join("c-non-regular.traj.json"))
            .expect("a non-regular trajectory entry should be creatable");
        write_session_trajectory(
            &corpus.join("aa-mixed"),
            "d-usable.traj.json",
            &aggregate_trajectory(6, 2, 0, 0, 0, 3),
        );
        fs::write(trajectories.join("notes.txt"), b"not a trajectory")
            .expect("a non-trajectory document should persist");

        write_session_metrics(
            &corpus,
            "bb-no-directory",
            &base_session("mid", TerminalOutcome::Complete, 10),
        );
        write_session_metrics(
            &corpus,
            "cc-empty-directory",
            &base_session("mid", TerminalOutcome::Complete, 10),
        );
        fs::create_dir_all(corpus.join("cc-empty-directory").join("trajectories"))
            .expect("an empty trajectories directory should be creatable");

        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("unusable trajectories never abort the table");
        let table = table_section(&digest);

        assert_eq!(
            table,
            concat!(
                "## Recent & Incomplete Sessions\n",
                "\n",
                "| Session | Outcome | Steps | Tool Failures | Compactions |\n",
                "| --- | --- | --- | --- | --- |\n",
                "| aa-mixed | complete | 11 | 5 | 5 |\n",
                "| bb-no-directory | complete | 0 | 0 | 0 |\n",
                "| cc-empty-directory | complete | 0 | 0 | 0 |\n",
            ),
            "only usable trajectories contribute to the aggregates: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: regular files directly under the corpus and nested
    /// directories inside a session are not sessions of their own.
    #[test]
    fn when_diagnostic_digest_given_regular_files_and_nested_dirs_then_excludes_them_from_table() {
        let root = scratch_dir("diagnose-table-non-sessions");
        let corpus = root.join("corpus");
        fs::create_dir_all(&corpus).expect("the corpus should be creatable");

        write_session_metrics(
            &corpus,
            "a-session",
            &base_session("mid", TerminalOutcome::Complete, 10),
        );
        let nested = corpus.join("a-session");
        write_session_metrics(
            &nested,
            "nested-session",
            &base_session("mid", TerminalOutcome::Retry, 10),
        );
        write_session_trajectory(
            &nested.join("nested-session"),
            "only.traj.json",
            &aggregate_trajectory(99, 99, 99, 99, 99, 99),
        );

        fs::write(
            corpus.join("b-notes.json"),
            serde_json::to_vec(&base_session("mid", TerminalOutcome::Retry, 10))
                .expect("the regular file should serialize"),
        )
        .expect("the regular corpus file should persist");

        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("non-session entries never abort the table");
        let table = table_section(&digest);

        assert_eq!(
            table,
            concat!(
                "## Recent & Incomplete Sessions\n",
                "\n",
                "| Session | Outcome | Steps | Tool Failures | Compactions |\n",
                "| --- | --- | --- | --- | --- |\n",
                "| a-session | complete | 0 | 0 | 0 |\n",
            ),
            "only direct child session directories render: {digest}"
        );
        assert!(
            !table.contains("nested-session"),
            "a nested directory is not a session of its own: {digest}"
        );
        assert!(
            !table.contains("b-notes.json"),
            "a regular corpus file is not a session: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a corpus whose newest session and newest
    /// incomplete session differ expands both in full after the table, newest
    /// first, and the document stays deterministic with one trailing newline.
    #[test]
    fn when_diagnostic_digest_given_corpus_with_distinct_newest_incomplete_then_appends_two_expansions_in_order()
     {
        let root = scratch_dir("diagnose-expansions-distinct");
        let corpus = root.join("corpus");
        fs::create_dir_all(&corpus).expect("the corpus should be creatable");

        let mut retried = base_session("mid", TerminalOutcome::Retry, 2222);
        retried.terminal_detail = Some("review".to_string());
        write_session_metrics(&corpus, "01-incomplete", &retried);
        write_session_metrics(
            &corpus,
            "02-newest",
            &base_session("mid", TerminalOutcome::Complete, 1111),
        );

        let newest = render_session_digest(&corpus.join("02-newest"))
            .expect("the newest session digest renders");
        let incomplete = render_session_digest(&corpus.join("01-incomplete"))
            .expect("the newest incomplete session digest renders");
        assert_ne!(
            newest, incomplete,
            "the two expanded sessions must be distinguishable"
        );

        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("a corpus with sessions renders");
        let newest_at = digest
            .find(&newest)
            .expect("the newest expansion is present");
        let incomplete_at = digest
            .find(&incomplete)
            .expect("the newest incomplete expansion is present");
        let table_at = digest
            .find("## Recent & Incomplete Sessions")
            .expect("the recent-sessions table is present");

        assert!(
            table_at < newest_at && newest_at < incomplete_at,
            "the table precedes the newest expansion, which precedes the incomplete one: {digest}"
        );
        assert_eq!(
            digest.matches("# Session Digest").count(),
            2,
            "exactly two sessions are expanded: {digest}"
        );
        assert!(
            digest.ends_with(&format!("\n\n{newest}\n{incomplete}")),
            "both expansions are appended verbatim in newest-first order: {digest}"
        );
        assert!(has_line(&digest, "- Elapsed: 1111 ms"));
        assert!(has_line(&digest, "- Elapsed: 2222 ms"));
        assert!(has_line(&digest, "- Terminal outcome: retry: review"));
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );

        let repeated = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("the corpus renders deterministically");
        assert_eq!(digest, repeated, "a fixed corpus tree renders identically");

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: when the newest session is itself the newest
    /// incomplete session, or every session is complete, exactly one expansion
    /// is appended.
    #[test]
    fn when_diagnostic_digest_given_newest_is_newest_incomplete_then_appends_single_expansion() {
        let root = scratch_dir("diagnose-expansions-single");
        let coincident = root.join("coincident");
        fs::create_dir_all(&coincident).expect("the corpus should be creatable");
        write_session_metrics(
            &coincident,
            "01-complete",
            &base_session("mid", TerminalOutcome::Complete, 1000),
        );
        let mut retried = base_session("mid", TerminalOutcome::Retry, 2000);
        retried.terminal_detail = Some("review".to_string());
        write_session_metrics(&coincident, "02-incomplete", &retried);

        let newest = render_session_digest(&coincident.join("02-incomplete"))
            .expect("the newest session digest renders");
        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(coincident.clone()))
            .expect("a corpus with sessions renders");

        assert_eq!(
            digest.matches("# Session Digest").count(),
            1,
            "the newest session is the newest incomplete session, so it expands once: {digest}"
        );
        assert!(
            digest.ends_with(&format!("\n\n{newest}")),
            "the single expansion is the newest session digest verbatim: {digest}"
        );
        assert!(has_line(&digest, "- Elapsed: 2000 ms"));
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );

        let all_complete = root.join("all-complete");
        fs::create_dir_all(&all_complete).expect("the corpus should be creatable");
        write_session_metrics(
            &all_complete,
            "01-complete",
            &base_session("mid", TerminalOutcome::Complete, 1000),
        );
        write_session_metrics(
            &all_complete,
            "02-complete",
            &base_session("mid", TerminalOutcome::Complete, 2000),
        );

        let newest = render_session_digest(&all_complete.join("02-complete"))
            .expect("the newest session digest renders");
        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(all_complete.clone()))
            .expect("a corpus with no incomplete session renders");

        assert_eq!(
            digest.matches("# Session Digest").count(),
            1,
            "a corpus with no incomplete session expands only its newest session: {digest}"
        );
        assert!(
            digest.ends_with(&format!("\n\n{newest}")),
            "the single expansion is the newest complete session digest verbatim: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge case: however many sessions a corpus holds, expansions stay capped
    /// at two -- the newest session and the newest incomplete one.
    #[test]
    fn when_diagnostic_digest_given_large_corpus_then_never_expands_third_session() {
        let root = scratch_dir("diagnose-expansions-large");
        let corpus = root.join("corpus");
        fs::create_dir_all(&corpus).expect("the corpus should be creatable");

        for index in 0..20 {
            let retried = index % 3 == 0;
            let outcome = if retried {
                TerminalOutcome::Retry
            } else {
                TerminalOutcome::Complete
            };
            let mut metrics = base_session("mid", outcome, 1000 + index);
            if retried {
                metrics.terminal_detail = Some("review".to_string());
            }
            write_session_metrics(&corpus, &format!("session-{index:02}"), &metrics);
        }

        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("a large corpus renders");
        let expansion_count = digest.matches("# Session Digest").count();

        assert!(
            expansion_count <= 2,
            "no third session is ever expanded: {expansion_count} expansions in {digest}"
        );
        let newest = render_session_digest(&corpus.join("session-19"))
            .expect("the newest session digest renders");
        let newest_incomplete = render_session_digest(&corpus.join("session-18"))
            .expect("the newest incomplete session digest renders");
        assert!(
            digest.ends_with(&format!("\n\n{newest}\n{newest_incomplete}")),
            "only the newest and newest-incomplete sessions expand, in that order: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the digest ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: an unreadable corpus root and an unreadable expansion session
    /// both surface their own read error instead of a partial document. The
    /// assertions are only meaningful where permissions are reliably enforced.
    #[test]
    fn when_diagnostic_digest_given_unreadable_expansion_session_then_propagates_error() {
        let root = scratch_dir("diagnose-expansions-errors");
        let corpus = root.join("corpus");
        write_session_metrics(
            &corpus,
            "aa-readable",
            &base_session("mid", TerminalOutcome::Complete, 1000),
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let denied = corpus.join("zz-denied");
            fs::create_dir_all(&denied).expect("the denied session should be creatable");
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o000))
                .expect("the session permissions should be settable");
            let enforced = fs::read_dir(&denied).is_err();
            if enforced {
                let expected =
                    fs::read_dir(&denied).expect_err("the denied session cannot be listed");
                let error = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
                    .expect_err("an unreadable expansion session aborts the corpus digest");
                assert_eq!(
                    error.kind(),
                    expected.kind(),
                    "the expansion's own read error kind propagates unchanged"
                );
                assert_eq!(
                    error.to_string(),
                    expected.to_string(),
                    "the expansion's own read error text propagates unchanged"
                );
            }
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o755))
                .expect("the session permissions should be restorable");

            fs::set_permissions(&corpus, fs::Permissions::from_mode(0o000))
                .expect("the corpus permissions should be settable");
            let enforced = fs::read_dir(&corpus).is_err();
            if enforced {
                let expected =
                    fs::read_dir(&corpus).expect_err("the denied corpus cannot be listed");
                let error = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
                    .expect_err("an unreadable corpus root aborts the corpus digest");
                assert_eq!(
                    error.kind(),
                    expected.kind(),
                    "the corpus root's own read error kind propagates unchanged"
                );
                assert_eq!(
                    error.to_string(),
                    expected.to_string(),
                    "the corpus root's own read error text propagates unchanged"
                );
            }
            fs::set_permissions(&corpus, fs::Permissions::from_mode(0o755))
                .expect("the corpus permissions should be restorable");
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// A scripted transport double at the external HTTP boundary: it records
    /// the URL of every request it is handed and answers with an empty success,
    /// so a test observes whether the classifier boundary was touched at all
    /// without ever reaching a network.
    #[derive(Default)]
    struct RecordingTransport {
        sent: std::sync::Mutex<Vec<String>>,
    }

    impl crate::api::Transport for RecordingTransport {
        fn send(
            &self,
            outgoing: &crate::api::Outgoing,
        ) -> Result<crate::api::RawResponse, crate::api::CallError> {
            self.sent
                .lock()
                .expect("the recording transport is never poisoned")
                .push(outgoing.url.clone());
            Ok(crate::api::RawResponse {
                status: 200,
                body: "{}".to_string(),
            })
        }
    }

    /// The URLs the recording transport was handed, in send order.
    fn recorded_requests(transport: &RecordingTransport) -> Vec<String> {
        transport
            .sent
            .lock()
            .expect("the recording transport is never poisoned")
            .clone()
    }

    /// A configuration with the optional classifier configured, sending through
    /// the recording transport.
    fn recording_jeff_config(transport: Arc<RecordingTransport>) -> Config {
        let transport: Arc<dyn crate::api::Transport> = transport;
        Config::new("http://mid.test/v1/chat/completions", "mid-model", None)
            .with_jeff("http://jeff.test/v1/decisions", "jeff-model", None)
            .with_transport(transport)
    }

    /// A configuration with no optional classifier, sending through the
    /// recording transport.
    fn recording_plain_config(transport: Arc<RecordingTransport>) -> Config {
        let transport: Arc<dyn crate::api::Transport> = transport;
        Config::new("http://mid.test/v1/chat/completions", "mid-model", None)
            .with_transport(transport)
    }

    /// Write `count` direct child session directories, each holding one
    /// analyzed complete run, under a corpus root.
    fn write_complete_sessions(corpus: &Path, count: usize) {
        for index in 1..=count {
            write_session_metrics(
                corpus,
                &format!("session-{index:02}"),
                &base_session("implement", TerminalOutcome::Complete, 1_500),
            );
        }
    }

    /// Core entry-point behavior: ten ascending child sessions are classified
    /// by exactly one batch whose states run newest-first and whose three
    /// Core entry-point behavior: ten ascending child sessions are classified
    /// by one semantic batch whose compact states are exactly the newest-first
    /// selection and whose three questions are the fixed triage questions in
    /// order.
    #[test]
    fn when_corpus_classified_given_ten_sessions_then_sends_one_batch_newest_first_with_three_questions_in_order()
     {
        let root = scratch_dir("triage-ten-sessions");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 10);
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let classifier = scripted_classifier(&[
            ("session-01", (0.10, "healthy", 1.0, 10)),
            ("session-02", (0.10, "healthy", 1.0, 10)),
            ("session-03", (0.10, "healthy", 1.0, 10)),
            ("session-04", (0.10, "healthy", 1.0, 10)),
            ("session-05", (0.10, "healthy", 1.0, 10)),
            ("session-06", (0.10, "healthy", 1.0, 10)),
            ("session-07", (0.10, "healthy", 1.0, 10)),
            ("session-08", (0.10, "healthy", 1.0, 10)),
            ("session-09", (0.10, "healthy", 1.0, 10)),
            ("session-10", (0.10, "healthy", 1.0, 10)),
        ]);
        let config = scripted_classifier_config(classifier.clone(), None);
        let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
        let enriched = render_enriched_diagnostic_digest(&target, &config)
            .expect("the enriched digest renders");
        assert!(
            enriched.starts_with(&plain),
            "the deterministic digest remains the prefix: {enriched}"
        );

        let requests = classifier.requests();
        assert_eq!(
            requests.len(),
            10,
            "the whole corpus is one semantic batch with one request per session"
        );
        let expected: Vec<String> = (1..=10)
            .rev()
            .map(|index| format!("session-{index:02}"))
            .collect();
        let mut newest_first = recorded_state_names(&requests);
        newest_first.sort_by(|left, right| right.cmp(left));
        assert_eq!(
            newest_first, expected,
            "the states are exactly the newest-first selection, ten down to one"
        );

        let questions = requests[0]
            .questions
            .as_array()
            .expect("the request carries its questions as a JSON array");
        assert_eq!(questions.len(), 3, "the batch asks exactly three questions");
        assert_eq!(
            questions[0]["name"], "silent_defect",
            "the first question is the silent-defect predicate"
        );
        assert_eq!(questions[0]["type"], "predicate");
        let choices: Vec<&str> = questions[1]["choices"]
            .as_array()
            .expect("the locus question carries its choices")
            .iter()
            .map(|choice| {
                choice["value"]
                    .as_str()
                    .expect("every choice carries its value")
            })
            .collect();
        assert_eq!(
            questions[1]["name"], "failure_locus",
            "the second question is the failure-locus choice"
        );
        assert_eq!(questions[1]["type"], "choice");
        assert_eq!(
            choices,
            vec![
                "healthy",
                "plan_scope",
                "ticket_slicing",
                "code_gate",
                "context_compaction",
                "provider_tool",
            ],
            "the failure locus choices keep their exact order and vocabulary"
        );
        assert_eq!(
            questions[2]["name"], "diagnostic_value",
            "the third question is the diagnostic-value score"
        );
        assert_eq!(questions[2]["type"], "score");
        assert_eq!(
            questions[2]["levels"]
                .as_array()
                .expect("the score question carries its levels")
                .len(),
            5,
            "the score exposes exactly levels one to five"
        );
        assert!(
            requests
                .iter()
                .all(|request| request.questions == requests[0].questions),
            "every request in the batch carries the same three questions in order"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// The serialized byte length of one classifier state.
    fn encoded_state_len(state: &serde_json::Value) -> usize {
        serde_json::to_vec(state)
            .expect("the compact state serializes")
            .len()
    }

    /// Write one Markdown handoff document whose first line is the heading.
    fn write_heading(session: &Path, file: &str, heading: &str) {
        fs::write(session.join(file), format!("{heading}\n\nBody.\n"))
            .expect("the handoff heading should persist");
    }

    /// Boundary: seventy child sessions select exactly the sixty-four newest,
    /// Boundary: seventy child sessions select exactly the sixty-four newest,
    /// excluding the six oldest by lexical name.
    #[test]
    fn when_corpus_classified_given_seventy_sessions_then_excludes_six_oldest_and_sends_newest_sixty_four()
     {
        let root = scratch_dir("triage-seventy-sessions");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 70);
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let transport = scripted_classifier_transport(|_| {
            Ok(crate::api::RawResponse {
                status: 200,
                body: scripted_answer_body(ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                }),
            })
        });
        let config = scripted_jeff_config(Arc::clone(&transport));
        render_enriched_diagnostic_digest(&target, &config).expect("the enriched digest renders");

        let requests = transport.requests();
        let expected: Vec<String> = (7..=70)
            .map(|index| format!("session-{index:02}"))
            .collect();
        assert_eq!(
            sorted_recorded_state_names(&requests),
            expected,
            "exactly the sixty-four newest sessions are sent"
        );
        let names = sorted_recorded_state_names(&requests);
        for index in 1..=6 {
            let oldest = format!("session-{index:02}");
            assert!(
                !names.contains(&oldest),
                "the oldest session {oldest} is excluded"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a session with very long plan and change-summary
    /// headings and a sibling without either both build states within the
    /// Edge-case table: a session with very long plan and change-summary
    /// headings and a sibling without either both build states within the
    /// four-kibibyte cap instead of failing.
    #[test]
    fn when_session_state_built_given_long_or_absent_headings_then_stays_within_four_kibibytes_without_failing()
     {
        let root = scratch_dir("triage-long-headings");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 8);
        let long_plan = format!("# {}", "plan-heading-".repeat(600));
        let long_summary = format!("# {}", "summary-heading-".repeat(600));
        write_heading(&corpus.join("session-08"), "plan.md", &long_plan);
        write_heading(
            &corpus.join("session-08"),
            "change-summary.md",
            &long_summary,
        );
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let transport = scripted_classifier_transport(|_| {
            Ok(crate::api::RawResponse {
                status: 200,
                body: scripted_answer_body(ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                }),
            })
        });
        let config = scripted_jeff_config(Arc::clone(&transport));
        render_enriched_diagnostic_digest(&target, &config)
            .expect("long or absent headings never fail the digest");

        let requests = transport.requests();
        assert_eq!(requests.len(), 8, "the corpus is one batch of eight states");
        for request in &requests {
            let encoded = encoded_state_len(&request.state);
            assert!(
                encoded <= 4096,
                "every state stays within four kibibytes, got {encoded}: {}",
                request.state
            );
        }

        let long_state = requests
            .iter()
            .map(|request| &request.state)
            .find(|state| state["session"] == "session-08")
            .expect("the long-heading session is classified");
        let plan_heading = long_state["plan_heading"]
            .as_str()
            .expect("the long plan heading is carried");
        assert!(
            plan_heading.len() < long_plan.len(),
            "the long plan heading is truncated to fit"
        );
        assert!(
            long_plan.starts_with(plan_heading),
            "the truncated plan heading stays a known prefix"
        );
        let summary_heading = long_state["change_summary_heading"]
            .as_str()
            .expect("the long change-summary heading is carried");
        assert!(
            summary_heading.len() < long_summary.len(),
            "the long change-summary heading is truncated to fit"
        );
        assert!(
            long_summary.starts_with(summary_heading),
            "the truncated change-summary heading stays a known prefix"
        );

        let absent_state = requests
            .iter()
            .map(|request| &request.state)
            .find(|state| state["session"] == "session-07")
            .expect("the heading-free session is classified");
        for field in ["plan_heading", "change_summary_heading"] {
            assert!(
                absent_state.get(field).is_none()
                    || absent_state[field].as_str().is_some_and(str::is_empty),
                "an absent {field} is omitted or empty in the state: {absent_state}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: one corrupt metrics document is skipped rather than aborting
    /// Boundary: one corrupt metrics document is skipped rather than aborting
    /// the digest, and every readable sibling is still classified.
    #[test]
    fn when_corpus_classified_given_one_corrupt_session_then_skips_it_and_classifies_readable_siblings()
     {
        let root = scratch_dir("triage-corrupt-session");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 8);
        let corrupt = corpus.join("session-09");
        fs::create_dir_all(&corrupt).expect("the corrupt session should be creatable");
        fs::write(corrupt.join(METRICS_FILE_NAME), b"{ not valid json")
            .expect("the corrupt metrics document should persist");
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let transport = scripted_classifier_transport(|_| {
            Ok(crate::api::RawResponse {
                status: 200,
                body: scripted_answer_body(ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                }),
            })
        });
        let config = scripted_jeff_config(Arc::clone(&transport));
        let enriched = render_enriched_diagnostic_digest(&target, &config)
            .expect("one corrupt session never aborts the enriched digest");

        let requests = transport.requests();
        let expected: Vec<String> = (1..=8).map(|index| format!("session-{index:02}")).collect();
        assert_eq!(
            sorted_recorded_state_names(&requests),
            expected,
            "the readable siblings stay classified"
        );
        assert!(
            !recorded_state_names(&requests).contains(&"session-09".to_string()),
            "the corrupt session contributes no state"
        );
        assert!(
            !enriched.is_empty(),
            "the enriched digest still renders its deterministic prefix"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract and invariant check: every classified session contributes a
    /// JSON object within the size cap that carries its own session name, even
    /// Contract and invariant check: every classified session contributes a
    /// JSON object within the size cap that carries its own session name, even
    /// when its terminal detail is far too long to fit.
    #[test]
    fn when_corpus_classified_given_any_session_then_each_state_is_json_object_within_size_cap_carrying_session_name()
     {
        let root = scratch_dir("triage-state-contract");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 8);
        let mut oversized = base_session("implement", TerminalOutcome::Complete, 1_500);
        oversized.terminal_detail = Some("detail-".repeat(3_000));
        write_session_metrics(&corpus, "session-08", &oversized);
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let transport = scripted_classifier_transport(|_| {
            Ok(crate::api::RawResponse {
                status: 200,
                body: scripted_answer_body(ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                }),
            })
        });
        let config = scripted_jeff_config(Arc::clone(&transport));
        render_enriched_diagnostic_digest(&target, &config).expect("the enriched digest renders");

        let requests = transport.requests();
        assert_eq!(requests.len(), 8, "every session contributes a state");
        let expected: Vec<String> = (1..=8)
            .rev()
            .map(|index| format!("session-{index:02}"))
            .collect();
        let mut newest_first = recorded_state_names(&requests);
        newest_first.sort_by(|left, right| right.cmp(left));
        assert_eq!(
            newest_first, expected,
            "every session contributes its own named state"
        );
        for request in &requests {
            let state = &request.state;
            assert!(state.is_object(), "every state is a JSON object: {state}");
            assert!(
                state["session"]
                    .as_str()
                    .is_some_and(|name| !name.is_empty()),
                "every state carries a non-empty session name: {state}"
            );
            let encoded = encoded_state_len(state);
            assert!(
                encoded <= 4096,
                "every state stays within four kibibytes, got {encoded}: {state}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a single-session target never reaches the
    /// classifier, so a configured Jeff deployment still renders exactly the
    /// plain session digest without sending a request.
    #[test]
    fn when_corpus_diagnosed_given_single_session_and_configured_classifier_then_matches_plain_digest_with_no_classifier_requests()
     {
        let root = scratch_dir("enriched-single-session");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 1);
        let target = DiagnoseTarget::Session(corpus.join("session-01"));

        let recording = Arc::new(RecordingTransport::default());
        let config = recording_jeff_config(Arc::clone(&recording));
        assert!(
            config.has_jeff(),
            "the configured-classifier case needs a Jeff block"
        );

        let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
        let enriched = render_enriched_diagnostic_digest(&target, &config)
            .expect("the enriched digest renders");

        assert_eq!(
            enriched, plain,
            "a single session renders the plain digest byte for byte"
        );
        assert!(
            enriched.starts_with("# Session Digest\n"),
            "the single session digest is rendered as-is: {enriched}"
        );
        assert!(
            has_line(&enriched, "- Terminal outcome: complete"),
            "the single session's known terminal state is rendered: {enriched}"
        );
        assert_eq!(
            recorded_requests(&recording),
            Vec::<String>::new(),
            "a single session sends the classifier no request"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: seven child sessions sit one below the batch floor, so a
    /// configured classifier is never asked and the corpus document is the
    /// plain one byte for byte.
    #[test]
    fn when_corpus_diagnosed_given_seven_sessions_and_configured_classifier_then_matches_plain_digest_with_no_classifier_requests()
     {
        let root = scratch_dir("enriched-seven-sessions");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 7);
        assert_eq!(
            fs::read_dir(&corpus)
                .expect("the corpus should be listable")
                .count(),
            7,
            "the fixture holds exactly seven child sessions"
        );
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let recording = Arc::new(RecordingTransport::default());
        let config = recording_jeff_config(Arc::clone(&recording));
        assert!(
            config.has_jeff(),
            "the configured-classifier case needs a Jeff block"
        );

        let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
        let enriched = render_enriched_diagnostic_digest(&target, &config)
            .expect("the enriched digest renders");

        assert_eq!(
            enriched, plain,
            "seven sessions render the plain digest byte for byte"
        );
        assert!(
            has_line(&enriched, "| session-01 | complete | 0 | 0 | 0 |"),
            "the plain session table is rendered: {enriched}"
        );
        assert_eq!(
            recorded_requests(&recording),
            Vec::<String>::new(),
            "seven sessions send the classifier no request"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a large corpus with no classifier configured, and a
    /// missing corpus root with a configured one, both stay on the plain digest
    /// and never send a request -- the second because zero child sessions is
    /// below the batch floor.
    #[test]
    fn when_corpus_diagnosed_given_unconfigured_or_missing_corpus_then_matches_plain_digest_with_no_classifier_requests()
     {
        let root = scratch_dir("enriched-unconfigured-or-missing");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 8);
        assert_eq!(
            fs::read_dir(&corpus)
                .expect("the corpus should be listable")
                .count(),
            8,
            "the fixture holds exactly eight child sessions"
        );

        let recording = Arc::new(RecordingTransport::default());
        let unconfigured = recording_plain_config(Arc::clone(&recording));
        assert!(!unconfigured.has_jeff(), "the Jeff block must be absent");
        assert!(
            unconfigured.jeff_decision_handle().is_none(),
            "an absent Jeff block yields no decision handle"
        );

        let target = DiagnoseTarget::Corpus(corpus.clone());
        let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
        let enriched = render_enriched_diagnostic_digest(&target, &unconfigured)
            .expect("the enriched digest renders");

        assert_eq!(
            enriched, plain,
            "an unconfigured classifier renders the plain digest byte for byte"
        );
        assert!(
            has_line(&enriched, "| session-08 | complete | 0 | 0 | 0 |"),
            "the plain session table is rendered: {enriched}"
        );
        assert_eq!(
            recorded_requests(&recording),
            Vec::<String>::new(),
            "an unconfigured classifier is never asked"
        );

        let missing = root.join("absent");
        let recording = Arc::new(RecordingTransport::default());
        let configured = recording_jeff_config(Arc::clone(&recording));
        assert!(
            configured.has_jeff(),
            "the missing-corpus case needs a configured classifier"
        );
        let target = DiagnoseTarget::Corpus(missing.clone());
        let plain = render_diagnostic_digest(&target).expect("the zero-run digest renders");
        let enriched = render_enriched_diagnostic_digest(&target, &configured)
            .expect("the enriched zero-run digest renders");

        assert_eq!(
            enriched, plain,
            "a missing corpus renders the plain zero-run digest byte for byte"
        );
        assert!(
            has_line(&enriched, "- No sessions found."),
            "the missing corpus states that no session exists: {enriched}"
        );
        assert_eq!(
            recorded_requests(&recording),
            Vec::<String>::new(),
            "a missing corpus sends the classifier no request"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: a deterministic render that fails keeps its own error, even
    /// when a classifier is configured, rather than becoming a fallback
    /// document.
    #[test]
    fn when_corpus_diagnosed_given_unreadable_session_path_then_propagates_plain_digest_error_unchanged()
     {
        let root = scratch_dir("enriched-plain-error");
        let file = root.join("not-a-directory.md");
        fs::write(&file, "# not a session\n").expect("the regular file should persist");
        let missing = root.join("missing-session");

        let recording = Arc::new(RecordingTransport::default());
        let config = recording_jeff_config(Arc::clone(&recording));

        for path in [&file, &missing] {
            let expected = fs::read_dir(path).expect_err("the session path cannot be listed");
            let plain_error = render_diagnostic_digest(&DiagnoseTarget::Session(path.clone()))
                .expect_err("the plain digest cannot render");
            let error =
                render_enriched_diagnostic_digest(&DiagnoseTarget::Session(path.clone()), &config)
                    .expect_err("the enriched digest cannot render");

            assert_eq!(
                error.kind(),
                expected.kind(),
                "the unreadable path's own error kind is propagated unchanged"
            );
            assert_eq!(
                error.to_string(),
                expected.to_string(),
                "the unreadable path's own error text is propagated unchanged"
            );
            assert_eq!(
                error.kind(),
                plain_error.kind(),
                "the plain digest's error kind is propagated unchanged"
            );
            assert_eq!(
                error.to_string(),
                plain_error.to_string(),
                "the plain digest's error text is propagated unchanged"
            );
        }
        assert_eq!(
            recorded_requests(&recording),
            Vec::<String>::new(),
            "a failed plain render sends the classifier no request"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Regression: a corpus that already existed before the enriched entry
    /// point still renders the exact same plain document -- the same analyzed
    /// and skipped preamble, the same known mode row, the same session table
    /// and the same newest-session expansion.
    #[test]
    fn when_plain_digest_rendered_given_preexisting_corpus_then_output_remains_unchanged() {
        let root = scratch_dir("plain-digest-regression");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 2);

        let digest = render_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()))
            .expect("the plain corpus digest renders");

        assert!(
            digest.starts_with(
                "2 runs analyzed, 0 metrics files skipped\n\n# ejaj Execution Metrics\n"
            ),
            "the scorecard preamble and heading are unchanged: {digest}"
        );
        assert!(
            has_line(&digest, "| implement | 2 | 2 | 100.0% |"),
            "the known mode row is unchanged: {digest}"
        );
        assert_eq!(
            table_section(&digest),
            concat!(
                "## Recent & Incomplete Sessions\n",
                "\n",
                "| Session | Outcome | Steps | Tool Failures | Compactions |\n",
                "| --- | --- | --- | --- | --- |\n",
                "| session-01 | complete | 0 | 0 | 0 |\n",
                "| session-02 | complete | 0 | 0 | 0 |\n",
            ),
            "the session table is unchanged: {digest}"
        );
        assert!(
            digest.ends_with(concat!(
                "\n\n# Session Digest\n",
                "\n",
                "## Handoff Artifacts\n",
                "\n",
                "- None present.\n",
                "\n",
                "## Terminal State\n",
                "\n",
                "- Terminal outcome: complete\n",
                "- Elapsed: 1500 ms\n",
                "- Spec: not reached\n",
                "- Tickets: not reached\n",
                "- Triage: not reached\n",
                "- Review: not reached\n",
                "- Summary: not reached\n",
                "\n",
                "## Queue Status\n",
                "\n",
                "- Queue status: absent (tickets/queue-status.json).\n",
                "\n",
                "## Trajectories\n",
                "\n",
                "- None recorded.\n",
                "\n",
                "## Error Samples\n",
                "\n",
                "- None recorded.\n",
                "\n",
                "## Spill Inventory\n",
                "\n",
                "- None recorded.\n",
            )),
            "the newest-session expansion is unchanged: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the plain digest still ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// One session's scripted classifier answer: silent-defect probability,
    /// failure locus, diagnostic value and Jeff input tokens.
    type ScriptedClassification = (f64, &'static str, f64, u64);

    /// A script of literal per-session answers that becomes a scripted
    /// classifier transport.
    #[derive(Clone)]
    struct ScriptedAnswerSet {
        transport: Arc<ScriptedClassifierTransport>,
    }

    impl ScriptedAnswerSet {
        /// Every request this script's transport received, in send order.
        fn requests(&self) -> Vec<RecordedClassifierRequest> {
            self.transport.requests()
        }
    }

    impl IntoScriptedTransport for ScriptedAnswerSet {
        fn into_transport(self) -> Arc<ScriptedClassifierTransport> {
            self.transport
        }
    }

    /// A script of arbitrary per-session responses that becomes a scripted
    /// classifier transport.
    #[derive(Clone)]
    struct ScriptedResponder {
        transport: Arc<ScriptedClassifierTransport>,
    }

    impl IntoScriptedTransport for ScriptedResponder {
        fn into_transport(self) -> Arc<ScriptedClassifierTransport> {
            self.transport
        }
    }

    /// A script that can become the shared transport of a Jeff configuration.
    trait IntoScriptedTransport {
        fn into_transport(self) -> Arc<ScriptedClassifierTransport>;
    }

    /// The three well-formed classifier answers for one session.
    fn classification_answers(
        silent_defect: f64,
        failure_locus: &str,
        diagnostic_value: f64,
    ) -> BTreeMap<String, crate::llm::decisions::DecisionAnswer> {
        BTreeMap::from([
            (
                "silent_defect".to_string(),
                crate::llm::decisions::DecisionAnswer::Bool {
                    probability: silent_defect,
                },
            ),
            (
                "failure_locus".to_string(),
                crate::llm::decisions::DecisionAnswer::Choice {
                    choice: failure_locus.to_string(),
                    confidence: 1.0,
                    probabilities: BTreeMap::new(),
                },
            ),
            (
                "diagnostic_value".to_string(),
                crate::llm::decisions::DecisionAnswer::Score {
                    score: diagnostic_value,
                    confidence: 1.0,
                },
            ),
        ])
    }

    /// Build a scripted classifier from literal per-session answers.
    fn scripted_classifier(answers: &[(&str, ScriptedClassification)]) -> ScriptedAnswerSet {
        let converted: Vec<(&str, ScriptedAnswer)> = answers
            .iter()
            .map(
                |(name, (silent_defect, failure_locus, diagnostic_value, input_tokens))| {
                    (
                        *name,
                        ScriptedAnswer {
                            silent_defect: *silent_defect,
                            failure_locus,
                            diagnostic_value: *diagnostic_value,
                            input_tokens: *input_tokens,
                        },
                    )
                },
            )
            .collect();
        ScriptedAnswerSet {
            transport: scripted_answers_transport(&converted),
        }
    }

    /// Wrap an arbitrary per-session answer closure at the external decisions
    /// boundary, encoding each returned response as its decisions wire body.
    fn scripted_responder(
        respond: impl Fn(&str) -> Result<crate::llm::decisions::DecisionResponse, String>
        + Send
        + Sync
        + 'static,
    ) -> ScriptedResponder {
        let transport = scripted_classifier_transport(move |name| match respond(name) {
            Ok(response) => Ok(crate::api::RawResponse {
                status: 200,
                body: decisions_response_body(&response),
            }),
            Err(message) => Err(crate::api::CallError::Transport(message)),
        });
        ScriptedResponder { transport }
    }

    /// Encode one decoded decisions response as the wire body that would carry
    /// it, so a scripted responder exercises the real decoder.
    fn decisions_response_body(response: &crate::llm::decisions::DecisionResponse) -> String {
        let answers: Vec<serde_json::Value> = response
            .answers
            .iter()
            .map(|(name, answer)| match answer {
                crate::llm::decisions::DecisionAnswer::Bool { probability } => {
                    serde_json::json!({
                        "name": name,
                        "type": "predicate",
                        "probability": probability,
                    })
                }
                crate::llm::decisions::DecisionAnswer::Choice {
                    choice,
                    confidence,
                    probabilities,
                } => serde_json::json!({
                    "name": name,
                    "type": "choice",
                    "choice": choice,
                    "confidence": confidence,
                    "probabilities": probabilities,
                }),
                crate::llm::decisions::DecisionAnswer::Score { score, confidence } => {
                    serde_json::json!({
                        "name": name,
                        "type": "score",
                        "score": score,
                        "confidence": confidence,
                    })
                }
            })
            .collect();
        serde_json::json!({
            "answers": answers,
            "usage": { "input_tokens": response.usage.input_tokens },
        })
        .to_string()
    }

    /// A configuration whose Jeff transport is the scripted classifier,
    /// optionally carrying the given per-million input rate.
    fn scripted_classifier_config(
        script: impl IntoScriptedTransport,
        rate: Option<&str>,
    ) -> Config {
        match rate {
            Some(rate) => priced_scripted_jeff_config(script.into_transport(), rate),
            None => scripted_jeff_config(script.into_transport()),
        }
    }

    /// One answer a scripted classifier transport serves for a named session.
    #[derive(Clone, Copy)]
    struct ScriptedAnswer {
        silent_defect: f64,
        failure_locus: &'static str,
        diagnostic_value: f64,
        input_tokens: u64,
    }

    /// One decisions request the scripted transport received: the compact
    /// state and the questions exactly as they crossed the external boundary.
    #[derive(Clone)]
    struct RecordedClassifierRequest {
        state: serde_json::Value,
        questions: serde_json::Value,
    }

    /// A transport double at the external HTTP boundary: it serves one
    /// decisions response per compact state from a scripted per-session answer,
    /// so the real batch runner and decoder run end-to-end without a network.
    type ClassifierResponder =
        dyn Fn(&str) -> Result<crate::api::RawResponse, crate::api::CallError> + Send + Sync;

    struct ScriptedClassifierTransport {
        requests: std::sync::Mutex<Vec<RecordedClassifierRequest>>,
        answer: Box<ClassifierResponder>,
    }

    impl ScriptedClassifierTransport {
        /// Every request the transport received, in send order.
        fn requests(&self) -> Vec<RecordedClassifierRequest> {
            self.requests
                .lock()
                .expect("the scripted classifier transport is never poisoned")
                .clone()
        }
    }

    impl crate::api::Transport for ScriptedClassifierTransport {
        fn send(
            &self,
            outgoing: &crate::api::Outgoing,
        ) -> Result<crate::api::RawResponse, crate::api::CallError> {
            let encoded = outgoing
                .body
                .get("input")
                .and_then(serde_json::Value::as_str)
                .expect("a decisions request carries its encoded state");
            let state: serde_json::Value =
                serde_json::from_str(encoded).expect("a decisions request carries a JSON state");
            let questions = outgoing
                .body
                .get("questions")
                .cloned()
                .expect("a decisions request carries its questions");
            let name = state
                .get("session")
                .and_then(serde_json::Value::as_str)
                .expect("every classifier state carries its session name")
                .to_string();
            self.requests
                .lock()
                .expect("the scripted classifier transport is never poisoned")
                .push(RecordedClassifierRequest { state, questions });
            (self.answer)(&name)
        }
    }

    /// Build a scripted classifier transport from an arbitrary per-session
    /// responder.
    fn scripted_classifier_transport(
        answer: impl Fn(&str) -> Result<crate::api::RawResponse, crate::api::CallError>
        + Send
        + Sync
        + 'static,
    ) -> Arc<ScriptedClassifierTransport> {
        Arc::new(ScriptedClassifierTransport {
            requests: std::sync::Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    /// The decisions wire body a well-formed answer crosses the boundary as.
    fn scripted_answer_body(answer: ScriptedAnswer) -> String {
        serde_json::json!({
            "answers": [
                {
                    "name": "silent_defect",
                    "type": "predicate",
                    "probability": answer.silent_defect,
                },
                {
                    "name": "failure_locus",
                    "type": "choice",
                    "choice": answer.failure_locus,
                    "confidence": 1.0,
                    "probabilities": {},
                },
                {
                    "name": "diagnostic_value",
                    "type": "score",
                    "score": answer.diagnostic_value,
                    "confidence": 1.0,
                },
            ],
            "usage": { "input_tokens": answer.input_tokens },
        })
        .to_string()
    }

    /// Build a scripted transport whose per-session answer is fixed.
    fn scripted_answers_transport(
        answers: &[(&str, ScriptedAnswer)],
    ) -> Arc<ScriptedClassifierTransport> {
        let answers: BTreeMap<String, ScriptedAnswer> = answers
            .iter()
            .map(|(name, answer)| ((*name).to_string(), *answer))
            .collect();
        scripted_classifier_transport(move |name| {
            let answer = answers
                .get(name)
                .unwrap_or_else(|| panic!("the fixture scripts an answer for {name}"));
            Ok(crate::api::RawResponse {
                status: 200,
                body: scripted_answer_body(*answer),
            })
        })
    }

    /// A Jeff configuration whose shared transport is the scripted classifier.
    fn scripted_jeff_config(transport: Arc<ScriptedClassifierTransport>) -> Config {
        let transport: Arc<dyn crate::api::Transport> = transport;
        Config::new("http://mid.test/v1/chat/completions", "mid-model", None)
            .with_jeff("http://jeff.test/v1/decisions", "jeff-model", None)
            .with_transport(transport)
    }

    /// A resolved Jeff configuration carrying a per-million input price, with
    /// the scripted classifier as its shared transport.
    fn priced_scripted_jeff_config(
        transport: Arc<ScriptedClassifierTransport>,
        rate: &str,
    ) -> Config {
        let values = [
            ("LLM_MID_URL", "http://mid.test/v1/chat/completions"),
            ("LLM_MID_MODEL", "mid-model"),
            ("LLM_SMOLL_MODEL", "smoll-model"),
            ("LLM_SMOLL_API_KEY", "sk-smoll"),
            ("LLM_JEFF_URL", "http://jeff.test/v1/decisions"),
            ("LLM_JEFF_MODEL", "jeff-model"),
            ("LLM_JEFF_INPUT_PRICE_PER_MILLION_USD", rate),
        ];
        let environment = |name: &str| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        };
        let transport: Arc<dyn crate::api::Transport> = transport;
        Config::from_environment(&environment)
            .expect("the priced scripted classifier configuration resolves")
            .with_transport(transport)
    }

    /// The session names each recorded request carried, in send order.
    fn recorded_state_names(requests: &[RecordedClassifierRequest]) -> Vec<String> {
        requests
            .iter()
            .map(|request| {
                request.state["session"]
                    .as_str()
                    .expect("every recorded state carries its session name")
                    .to_string()
            })
            .collect()
    }

    /// The session names each recorded request carried, sorted ascending so a
    /// concurrent batch can be compared without depending on send order.
    fn sorted_recorded_state_names(requests: &[RecordedClassifierRequest]) -> Vec<String> {
        let mut names = recorded_state_names(requests);
        names.sort();
        names
    }

    /// The scripted short intro line that precedes every verbatim exemplar
    /// expansion.
    const EXEMPLAR_INTRO: &str = "The following sessions carry the highest diagnostic value across distinct failure loci and are expanded verbatim below.";

    /// Write one analyzed session per literal name and outcome.
    fn write_classified_sessions(corpus: &Path, sessions: &[(&str, TerminalOutcome)]) {
        for (name, outcome) in sessions {
            write_session_metrics(corpus, name, &base_session("implement", *outcome, 1_500));
        }
    }

    /// The text from one semantic heading up to the next level-two heading, or
    /// the end of the document for the final section.
    fn semantic_section<'a>(digest: &'a str, heading: &str) -> &'a str {
        let start = digest
            .find(heading)
            .unwrap_or_else(|| panic!("the digest must contain {heading}"));
        let content = start + heading.len();
        let end = digest[content..]
            .find("\n## ")
            .map(|offset| content + offset + 1)
            .unwrap_or(digest.len());
        &digest[start..end]
    }

    /// Core entry-point behavior: a classified corpus renders the deterministic
    /// digest unchanged as its prefix, then a triage section whose per-locus
    /// counts sum to the eight classified sessions and whose token line sums
    /// Core entry-point behavior: a classified corpus renders the deterministic
    /// digest unchanged as its prefix, then a triage section listing one line
    /// per non-zero failure locus and summing every response's Jeff input
    /// tokens.
    #[test]
    fn when_corpus_diagnosed_given_classified_sessions_then_starts_with_plain_digest_and_reports_locus_counts_and_token_sum()
     {
        let root = scratch_dir("semantic-triage-counts");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let transport = scripted_answers_transport(&[
            (
                "session-01",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 3.0,
                    input_tokens: 100,
                },
            ),
            (
                "session-02",
                ScriptedAnswer {
                    silent_defect: 0.20,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 200,
                },
            ),
            (
                "session-03",
                ScriptedAnswer {
                    silent_defect: 0.30,
                    failure_locus: "plan_scope",
                    diagnostic_value: 5.0,
                    input_tokens: 300,
                },
            ),
            (
                "session-04",
                ScriptedAnswer {
                    silent_defect: 0.40,
                    failure_locus: "plan_scope",
                    diagnostic_value: 2.0,
                    input_tokens: 400,
                },
            ),
            (
                "session-05",
                ScriptedAnswer {
                    silent_defect: 0.50,
                    failure_locus: "ticket_slicing",
                    diagnostic_value: 4.0,
                    input_tokens: 500,
                },
            ),
            (
                "session-06",
                ScriptedAnswer {
                    silent_defect: 0.60,
                    failure_locus: "code_gate",
                    diagnostic_value: 4.5,
                    input_tokens: 600,
                },
            ),
            (
                "session-07",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "context_compaction",
                    diagnostic_value: 1.5,
                    input_tokens: 700,
                },
            ),
            (
                "session-08",
                ScriptedAnswer {
                    silent_defect: 0.20,
                    failure_locus: "provider_tool",
                    diagnostic_value: 2.5,
                    input_tokens: 800,
                },
            ),
        ]);
        let config = scripted_jeff_config(Arc::clone(&transport));
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
        let digest = render_enriched_diagnostic_digest(&target, &config)
            .expect("the enriched digest renders");

        assert!(
            digest.starts_with(&plain),
            "the deterministic digest is the exact prefix: {digest}"
        );
        assert!(
            digest[plain.len()..].starts_with("\n## Semantic Corpus Triage\n"),
            "semantic triage follows the deterministic digest after a blank line: {digest}"
        );
        let triage = semantic_section(&digest, "## Semantic Corpus Triage");
        assert!(
            has_line(triage, "- Classified sessions: 8"),
            "all eight sessions are classified: {triage}"
        );
        for (locus, count) in [
            ("healthy", 2),
            ("plan_scope", 2),
            ("ticket_slicing", 1),
            ("code_gate", 1),
            ("context_compaction", 1),
            ("provider_tool", 1),
        ] {
            assert!(
                has_line(triage, &format!("- {locus}: {count}")),
                "the {locus} count is {count}: {triage}"
            );
        }
        assert!(
            has_line(triage, "- Jeff input tokens: 3600"),
            "the token line sums every response's input tokens: {triage}"
        );
        assert!(
            !triage.contains("Estimated cost"),
            "an unpriced classifier reports only tokens: {triage}"
        );
        assert_eq!(
            recorded_state_names(&transport.requests()).len(),
            8,
            "every classified session crosses the real transport exactly once"
        );
        let flagged = semantic_section(&digest, "## Flagged False-Green Sessions");
        assert!(
            has_line(flagged, "- None flagged."),
            "a corpus below the threshold flags no session: {flagged}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a priced classifier reports the six-decimal estimated
    /// cost of the summed input tokens at the configured rate, while an
    /// Edge-case table: a priced classifier reports the six-decimal estimated
    /// cost of the summed input tokens at the configured rate, while an
    /// unpriced classifier reports only the tokens.
    #[test]
    fn when_triage_rendered_given_priced_classifier_then_shows_six_decimal_cost_and_given_unpriced_then_omits_cost()
     {
        let root = scratch_dir("semantic-triage-cost");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let answers = [
            (
                "session-01",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10_000,
                },
            ),
            (
                "session-02",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 20_000,
                },
            ),
            (
                "session-03",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 30_000,
                },
            ),
            (
                "session-04",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 63_456,
                },
            ),
            (
                "session-05",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 0,
                },
            ),
            (
                "session-06",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 0,
                },
            ),
            (
                "session-07",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 0,
                },
            ),
            (
                "session-08",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 0,
                },
            ),
        ];
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let priced = priced_scripted_jeff_config(scripted_answers_transport(&answers), "4.25");
        assert_eq!(priced.jeff_input_price(), Some(4.25));
        let priced_digest = render_enriched_diagnostic_digest(&target, &priced)
            .expect("the priced enriched digest renders");
        let priced_triage = semantic_section(&priced_digest, "## Semantic Corpus Triage");
        assert!(
            has_line(priced_triage, "- Jeff input tokens: 123456"),
            "the priced triage sums the tokens: {priced_triage}"
        );
        assert!(
            has_line(priced_triage, "- Estimated cost: $0.524688"),
            "123456 tokens at 4.25 per million is $0.524688: {priced_triage}"
        );

        let unpriced = scripted_jeff_config(scripted_answers_transport(&answers));
        assert_eq!(unpriced.jeff_input_price(), None);
        let unpriced_digest = render_enriched_diagnostic_digest(&target, &unpriced)
            .expect("the unpriced enriched digest renders");
        let unpriced_triage = semantic_section(&unpriced_digest, "## Semantic Corpus Triage");
        assert!(
            has_line(unpriced_triage, "- Jeff input tokens: 123456"),
            "the unpriced triage reports the tokens: {unpriced_triage}"
        );
        assert!(
            !unpriced_triage.contains("Estimated cost"),
            "an unpriced classifier omits the cost line: {unpriced_triage}"
        );
        let unpriced_exemplars = semantic_tail(&unpriced_digest, "## Semantic Exemplars");
        assert!(
            has_line(unpriced_exemplars, "- None selected."),
            "a healthy-only corpus selects no exemplar: {unpriced_exemplars}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// The text from one semantic heading through the end of the document,
    /// used for the final exemplar section whose expansions carry their own
    /// level-two headings.
    fn semantic_tail<'a>(digest: &'a str, heading: &str) -> &'a str {
        let start = digest
            .find(heading)
            .unwrap_or_else(|| panic!("the digest must contain {heading}"));
        &digest[start..]
    }

    /// The level-three exemplar labels in document order.
    fn exemplar_labels(section: &str) -> Vec<&str> {
        section
            .lines()
            .filter(|line| line.starts_with("### "))
            .collect()
    }

    /// Boundary: the false-green flag fires at exactly 0.70 for a nominally
    /// complete session, not at 0.69, and never for a non-complete session
    /// Boundary: the false-green flag fires at exactly 0.70 for a nominally
    /// complete session, not at 0.69, and never for a non-complete session
    /// however high its silent-defect probability.
    #[test]
    fn when_false_green_checked_given_probabilities_around_threshold_then_flags_only_nominally_complete_at_or_above_point_seven_zero()
     {
        let root = scratch_dir("semantic-false-green-threshold");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Retry),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let transport = scripted_answers_transport(&[
            (
                "session-01",
                ScriptedAnswer {
                    silent_defect: 0.70,
                    failure_locus: "plan_scope",
                    diagnostic_value: 3.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-02",
                ScriptedAnswer {
                    silent_defect: 0.69,
                    failure_locus: "plan_scope",
                    diagnostic_value: 2.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-03",
                ScriptedAnswer {
                    silent_defect: 0.95,
                    failure_locus: "code_gate",
                    diagnostic_value: 5.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-04",
                ScriptedAnswer {
                    silent_defect: 0.95,
                    failure_locus: "provider_tool",
                    diagnostic_value: 4.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-05",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-06",
                ScriptedAnswer {
                    silent_defect: 0.95,
                    failure_locus: "provider_tool",
                    diagnostic_value: 4.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-07",
                ScriptedAnswer {
                    silent_defect: 0.30,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-08",
                ScriptedAnswer {
                    silent_defect: 0.40,
                    failure_locus: "healthy",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                },
            ),
        ]);
        let config = scripted_jeff_config(Arc::clone(&transport));
        let digest =
            render_enriched_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()), &config)
                .expect("the enriched digest renders");

        let flagged = semantic_section(&digest, "## Flagged False-Green Sessions");
        assert_eq!(
            flagged,
            concat!(
                "## Flagged False-Green Sessions\n",
                "\n",
                "- session-03: silent-defect probability 0.95\n",
                "- session-06: silent-defect probability 0.95\n",
                "- session-01: silent-defect probability 0.70\n",
                "\n",
            ),
            "only the complete sessions at or above 0.70 are flagged, highest first: {flagged}"
        );
        assert!(
            !flagged.contains("session-02"),
            "0.69 stays below the flag threshold: {flagged}"
        );
        assert!(
            !flagged.contains("session-04"),
            "a non-complete session is never flagged false-green: {flagged}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Core behavior: exemplars take one session per non-healthy cluster, order
    /// equal scores by ascending session name, expand neither a healthy session
    /// nor any session twice, and append the top flagged false-green session
    /// Core behavior: exemplars take one session per non-healthy cluster, order
    /// equal scores by ascending session name, expand neither a healthy session
    /// nor any session twice, and append the top flagged false-green session
    /// when it is not already chosen. A short intro line precedes the first
    /// verbatim expansion.
    #[test]
    fn when_exemplars_chosen_given_equal_scores_and_few_clusters_then_applies_name_order_and_never_expands_healthy_or_twice()
     {
        let root = scratch_dir("semantic-exemplar-tie");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let transport = scripted_answers_transport(&[
            (
                "session-01",
                ScriptedAnswer {
                    silent_defect: 0.71,
                    failure_locus: "plan_scope",
                    diagnostic_value: 1.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-02",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "code_gate",
                    diagnostic_value: 4.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-03",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "plan_scope",
                    diagnostic_value: 2.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-04",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 5.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-05",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 4.9,
                    input_tokens: 10,
                },
            ),
            (
                "session-06",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 4.8,
                    input_tokens: 10,
                },
            ),
            (
                "session-07",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "plan_scope",
                    diagnostic_value: 4.0,
                    input_tokens: 10,
                },
            ),
            (
                "session-08",
                ScriptedAnswer {
                    silent_defect: 0.10,
                    failure_locus: "healthy",
                    diagnostic_value: 5.0,
                    input_tokens: 10,
                },
            ),
        ]);
        let config = scripted_jeff_config(Arc::clone(&transport));
        let digest =
            render_enriched_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()), &config)
                .expect("the enriched digest renders");

        let exemplars = semantic_tail(&digest, "## Semantic Exemplars");
        assert!(
            exemplars.starts_with(&format!(
                "## Semantic Exemplars\n\n{EXEMPLAR_INTRO}\n\n### session-02"
            )),
            "a short intro line precedes the first verbatim expansion: {exemplars}"
        );
        assert_eq!(
            exemplar_labels(exemplars),
            vec![
                "### session-02 (code_gate, diagnostic_value 4.00)",
                "### session-07 (plan_scope, diagnostic_value 4.00)",
                "### session-01 (plan_scope, diagnostic_value 1.00)",
            ],
            "only the two available non-healthy clusters and the flagged session expand: {exemplars}"
        );
        assert_eq!(
            exemplars.matches("# Session Digest").count(),
            3,
            "each chosen session is expanded exactly once: {exemplars}"
        );
        for healthy in ["session-04", "session-05", "session-06", "session-08"] {
            assert!(
                !exemplars.contains(&format!("### {healthy} (")),
                "healthy session {healthy} is never an exemplar: {exemplars}"
            );
        }
        for label in exemplar_labels(exemplars) {
            assert_eq!(
                exemplars.matches(label).count(),
                1,
                "the exemplar {label} is expanded once: {exemplars}"
            );
        }
        assert!(
            !exemplars.contains("(healthy,"),
            "healthy is never an exemplar cluster: {exemplars}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: three non-healthy clusters plus one separate flagged session
    /// expand four sessions at most, while a flagged session already among the
    /// three clusters is never expanded a second time.
    #[test]
    fn when_exemplars_chosen_given_three_clusters_and_a_flagged_session_then_caps_expansions_at_four_without_duplicates()
     {
        let root = scratch_dir("semantic-exemplar-budget");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let answers = [
            ("session-01", (0.10, "plan_scope", 5.0, 10)),
            ("session-02", (0.10, "code_gate", 4.0, 10)),
            ("session-03", (0.10, "provider_tool", 3.0, 10)),
            ("session-04", (0.80, "context_compaction", 2.0, 10)),
            ("session-05", (0.10, "healthy", 4.9, 10)),
            ("session-06", (0.10, "healthy", 4.8, 10)),
            ("session-07", (0.10, "healthy", 4.7, 10)),
            ("session-08", (0.10, "healthy", 4.6, 10)),
        ];
        let target = DiagnoseTarget::Corpus(corpus.clone());

        let extra = scripted_classifier_config(scripted_classifier(&answers), None);
        let digest = render_enriched_diagnostic_digest(&target, &extra)
            .expect("the enriched digest renders");
        let exemplars = semantic_tail(&digest, "## Semantic Exemplars");
        assert_eq!(
            exemplar_labels(exemplars),
            vec![
                "### session-01 (plan_scope, diagnostic_value 5.00)",
                "### session-02 (code_gate, diagnostic_value 4.00)",
                "### session-03 (provider_tool, diagnostic_value 3.00)",
                "### session-04 (context_compaction, diagnostic_value 2.00)",
            ],
            "three cluster exemplars plus the separate flagged session are expanded: {exemplars}"
        );
        assert_eq!(
            exemplars.matches("# Session Digest").count(),
            4,
            "the exemplar expansion is capped at four: {exemplars}"
        );

        let mut already_chosen = answers;
        already_chosen[0] = ("session-01", (0.80, "plan_scope", 5.0, 10));
        let overlap = scripted_classifier_config(scripted_classifier(&already_chosen), None);
        let digest = render_enriched_diagnostic_digest(&target, &overlap)
            .expect("the overlapping enriched digest renders");
        let exemplars = semantic_tail(&digest, "## Semantic Exemplars");
        assert_eq!(
            exemplar_labels(exemplars),
            vec![
                "### session-01 (plan_scope, diagnostic_value 5.00)",
                "### session-02 (code_gate, diagnostic_value 4.00)",
                "### session-03 (provider_tool, diagnostic_value 3.00)",
            ],
            "a flagged session already among the cluster exemplars is not repeated: {exemplars}"
        );
        assert_eq!(
            exemplars.matches("# Session Digest").count(),
            3,
            "no session is expanded twice: {exemplars}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract: the three semantic sections follow the deterministic digest in
    /// their fixed order and the whole document ends with one trailing newline.
    #[test]
    fn when_semantic_sections_rendered_given_classified_corpus_then_keeps_fixed_section_order_and_single_trailing_newline()
     {
        let root = scratch_dir("semantic-section-order");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let runner = scripted_classifier(&[
            ("session-01", (0.75, "plan_scope", 5.0, 10)),
            ("session-02", (0.10, "code_gate", 4.0, 10)),
            ("session-03", (0.10, "provider_tool", 3.0, 10)),
            ("session-04", (0.10, "healthy", 2.0, 10)),
            ("session-05", (0.10, "healthy", 2.0, 10)),
            ("session-06", (0.10, "healthy", 2.0, 10)),
            ("session-07", (0.10, "healthy", 2.0, 10)),
            ("session-08", (0.10, "healthy", 2.0, 10)),
        ]);
        let config = scripted_classifier_config(runner, None);
        let target = DiagnoseTarget::Corpus(corpus.clone());
        let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
        let digest = render_enriched_diagnostic_digest(&target, &config)
            .expect("the enriched digest renders");

        let triage = digest
            .find("## Semantic Corpus Triage")
            .expect("the triage section renders");
        let flagged = digest
            .find("## Flagged False-Green Sessions")
            .expect("the flagged section renders");
        let exemplars = digest
            .find("## Semantic Exemplars")
            .expect("the exemplar section renders");
        assert!(
            plain.len() < triage && triage < flagged && flagged < exemplars,
            "the semantic sections follow the plain digest in fixed order: {digest}"
        );
        for heading in [
            "## Semantic Corpus Triage",
            "## Flagged False-Green Sessions",
            "## Semantic Exemplars",
        ] {
            assert_eq!(
                digest.matches(heading).count(),
                1,
                "the {heading} section renders exactly once: {digest}"
            );
        }
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the enriched digest ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a response missing answers, a wrong-kind boolean, a
    /// wrong-kind score and an unknown failure locus all contribute no
    /// classification to the triage counts.
    #[test]
    fn when_answers_interpreted_given_missing_wrong_kind_and_unknown_locus_then_excludes_those_sessions_from_triage()
     {
        let root = scratch_dir("semantic-answer-validation");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let runner = scripted_responder(|name| {
            let (answers, input_tokens) = match name {
                "session-01" => (classification_answers(0.10, "healthy", 1.0), 10),
                "session-02" => (BTreeMap::new(), 0),
                "session-03" => {
                    let mut answers = classification_answers(0.10, "plan_scope", 1.0);
                    answers.insert(
                        "silent_defect".to_string(),
                        crate::llm::decisions::DecisionAnswer::Choice {
                            choice: "healthy".to_string(),
                            confidence: 1.0,
                            probabilities: BTreeMap::new(),
                        },
                    );
                    (answers, 0)
                }
                "session-04" => (classification_answers(0.10, "mystery_locus", 1.0), 0),
                "session-05" => {
                    let mut answers = classification_answers(0.10, "plan_scope", 1.0);
                    answers.insert(
                        "diagnostic_value".to_string(),
                        crate::llm::decisions::DecisionAnswer::Bool { probability: 0.5 },
                    );
                    (answers, 0)
                }
                "session-06" => (classification_answers(0.10, "plan_scope", 4.0), 10),
                "session-07" => (classification_answers(0.10, "code_gate", 4.0), 10),
                "session-08" => (classification_answers(0.10, "provider_tool", 4.0), 10),
                other => panic!("the fixture scripts an answer for {other}"),
            };
            Ok(crate::llm::decisions::DecisionResponse {
                answers,
                usage: TokenUsage {
                    input_tokens,
                    ..TokenUsage::default()
                },
            })
        });
        let config = scripted_classifier_config(runner, None);
        let digest =
            render_enriched_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()), &config)
                .expect("malformed answers never abort the enriched digest");

        let triage = semantic_section(&digest, "## Semantic Corpus Triage");
        assert!(
            has_line(triage, "- Classified sessions: 4"),
            "only the four well-formed responses are classified: {triage}"
        );
        for (locus, count) in [
            ("healthy", 1),
            ("plan_scope", 1),
            ("code_gate", 1),
            ("provider_tool", 1),
        ] {
            assert!(
                has_line(triage, &format!("- {locus}: {count}")),
                "the {locus} count includes only valid classifications: {triage}"
            );
        }
        assert!(
            has_line(triage, "- Jeff input tokens: 40"),
            "the token sum covers the four classified responses: {triage}"
        );
        assert!(
            !triage.contains("mystery_locus"),
            "an unknown locus is never reported as a cluster: {triage}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Maximum limit: summing every response's greatest input-token count
    /// saturates instead of overflowing or panicking.
    #[test]
    fn when_triage_rendered_given_maximum_input_tokens_then_saturates_the_summed_tokens() {
        let root = scratch_dir("semantic-token-saturation");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let runner = scripted_classifier(&[
            ("session-01", (0.10, "healthy", 1.0, u64::MAX)),
            ("session-02", (0.10, "healthy", 1.0, u64::MAX)),
            ("session-03", (0.10, "healthy", 1.0, u64::MAX)),
            ("session-04", (0.10, "healthy", 1.0, u64::MAX)),
            ("session-05", (0.10, "healthy", 1.0, u64::MAX)),
            ("session-06", (0.10, "healthy", 1.0, u64::MAX)),
            ("session-07", (0.10, "healthy", 1.0, u64::MAX)),
            ("session-08", (0.10, "healthy", 1.0, u64::MAX)),
        ]);
        let config = scripted_classifier_config(runner, None);
        let digest =
            render_enriched_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()), &config)
                .expect("maximum tokens never abort the enriched digest");

        let triage = semantic_section(&digest, "## Semantic Corpus Triage");
        assert!(
            has_line(triage, "- Jeff input tokens: 18446744073709551615"),
            "the token sum saturates at the u64 maximum: {triage}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// The marker a child copy of a classifier test sees when the parent is
    /// capturing the process-boundary warnings the real run wrote.
    const CLASSIFIER_WARNING_CHILD: &str = "EJAJ_METRICS_CLASSIFIER_WARNING_CHILD";

    /// Run one classifier test in a child copy of the test binary under its own
    /// exact name and return only the child's stderr, so a test can count the
    /// [WARN] lines that reached the real process boundary.
    fn classifier_warning_child_stderr(name: &str) -> String {
        let exe = std::env::current_exe().expect("the test binary path is known");
        let filter = format!("metrics::tests::{name}");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                filter.as_str(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CLASSIFIER_WARNING_CHILD, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("the child test process starts and is waited for");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "the child classifier run failed ({}):\n{stderr}",
            output.status
        );
        stderr
    }

    /// The [WARN] lines in one captured stderr stream, in order.
    fn warning_lines(stderr: &str) -> Vec<&str> {
        stderr
            .lines()
            .filter(|line| line.starts_with("[WARN]"))
            .collect()
    }

    /// Core failure behavior: when every batch item returns Err, the enriched
    /// digest returns the deterministic digest byte for byte, emits exactly one
    /// [WARN] through the process-wide status coordinator, and returns Ok.
    #[test]
    fn when_classifier_batch_fails_given_every_item_errors_then_returns_plain_digest_with_single_warning_and_no_error()
     {
        const NAME: &str = "when_classifier_batch_fails_given_every_item_errors_then_returns_plain_digest_with_single_warning_and_no_error";

        if std::env::var_os(CLASSIFIER_WARNING_CHILD).is_some() {
            let root = scratch_dir("classifier-total-transport-failure");
            let corpus = root.join("corpus");
            write_complete_sessions(&corpus, 8);
            let runner = scripted_responder(|name| Err(format!("transport error for {name}")));
            let config = scripted_classifier_config(runner, None);
            let target = DiagnoseTarget::Corpus(corpus.clone());

            let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
            let digest = render_enriched_diagnostic_digest(&target, &config)
                .expect("a total classifier failure returns without a caller error");
            assert_eq!(
                digest, plain,
                "a total classifier failure returns the deterministic digest byte for byte"
            );

            let _ = fs::remove_dir_all(&root);
            return;
        }

        let stderr = classifier_warning_child_stderr(NAME);
        let warnings = warning_lines(&stderr);
        assert_eq!(
            warnings.len(),
            1,
            "a total classifier failure emits exactly one warning line: {stderr}"
        );
    }

    /// Edge-case table: an HTTP error status (504) from every item degrades the
    /// Edge-case table: an HTTP error status (504) from every item degrades the
    /// same way a transport failure does, with the plain digest and one warning.
    #[test]
    fn when_batch_fails_given_http_error_status_then_degrades_like_transport_failure() {
        const NAME: &str =
            "when_batch_fails_given_http_error_status_then_degrades_like_transport_failure";

        if std::env::var_os(CLASSIFIER_WARNING_CHILD).is_some() {
            let root = scratch_dir("classifier-total-http-failure");
            let corpus = root.join("corpus");
            write_complete_sessions(&corpus, 8);
            let transport = scripted_classifier_transport(|_| {
                Ok(crate::api::RawResponse {
                    status: 504,
                    body: "{\"error\":{\"message\":\"gateway timeout\"}}".to_string(),
                })
            });
            let config = scripted_jeff_config(Arc::clone(&transport));
            assert!(config.has_jeff(), "the HTTP-failure case needs Jeff");
            let target = DiagnoseTarget::Corpus(corpus.clone());

            let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
            let digest = render_enriched_diagnostic_digest(&target, &config)
                .expect("an HTTP error status on every item returns without a caller error");
            assert_eq!(
                digest, plain,
                "an HTTP error status on every item degrades to the deterministic digest"
            );
            assert_eq!(
                transport.requests().len(),
                8,
                "the whole batch is attempted exactly once before degrading"
            );

            let _ = fs::remove_dir_all(&root);
            return;
        }

        let stderr = classifier_warning_child_stderr(NAME);
        let warnings = warning_lines(&stderr);
        assert_eq!(
            warnings.len(),
            1,
            "an HTTP error status on every item emits exactly one warning line: {stderr}"
        );
    }

    /// One successful classifier response carrying these answers and Jeff input
    /// tokens, at the external decision seam.
    fn classified_response(
        answers: BTreeMap<String, crate::llm::decisions::DecisionAnswer>,
        input_tokens: u64,
    ) -> Result<crate::llm::decisions::DecisionResponse, String> {
        Ok(crate::llm::decisions::DecisionResponse {
            answers,
            usage: TokenUsage {
                input_tokens,
                ..TokenUsage::default()
            },
        })
    }

    /// Failure tolerance: when only some batch items return Err, the semantic
    /// sections cover the successful sessions alone, the failed names appear
    /// nowhere in them, and no warning is emitted.
    #[test]
    fn when_classifier_batch_partly_fails_given_some_items_error_then_reports_only_successful_sessions_without_warning()
     {
        const NAME: &str = "when_classifier_batch_partly_fails_given_some_items_error_then_reports_only_successful_sessions_without_warning";

        if std::env::var_os(CLASSIFIER_WARNING_CHILD).is_some() {
            let root = scratch_dir("classifier-partial-failure");
            let corpus = root.join("corpus");
            write_complete_sessions(&corpus, 8);
            let runner = scripted_responder(|name| match name {
                "session-01" | "session-02" | "session-03" => {
                    Err(format!("transport error for {name}"))
                }
                "session-04" => {
                    classified_response(classification_answers(0.10, "healthy", 1.0), 10)
                }
                "session-05" => {
                    classified_response(classification_answers(0.10, "plan_scope", 5.0), 10)
                }
                "session-06" => {
                    classified_response(classification_answers(0.10, "code_gate", 4.0), 10)
                }
                "session-07" => {
                    classified_response(classification_answers(0.10, "provider_tool", 3.0), 10)
                }
                "session-08" => {
                    classified_response(classification_answers(0.10, "context_compaction", 2.0), 10)
                }
                other => panic!("the fixture scripts an answer for {other}"),
            });
            let config = scripted_classifier_config(runner, None);
            let target = DiagnoseTarget::Corpus(corpus.clone());

            let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
            let digest = render_enriched_diagnostic_digest(&target, &config)
                .expect("a partial classifier failure returns without a caller error");
            assert!(
                digest.starts_with(&plain),
                "the successful subset still renders the deterministic prefix: {digest}"
            );

            let triage = semantic_section(&digest, "## Semantic Corpus Triage");
            assert!(
                has_line(triage, "- Classified sessions: 5"),
                "only the five successful items are counted: {triage}"
            );
            for (locus, count) in [
                ("healthy", 1),
                ("plan_scope", 1),
                ("code_gate", 1),
                ("provider_tool", 1),
                ("context_compaction", 1),
            ] {
                assert!(
                    has_line(triage, &format!("- {locus}: {count}")),
                    "the {locus} count covers the successful subset only: {triage}"
                );
            }
            assert!(
                !has_line(triage, "- ticket_slicing: 0"),
                "a zero-count locus never gets its own line: {triage}"
            );
            assert!(
                has_line(triage, "- Jeff input tokens: 50"),
                "the token sum covers the successful responses only: {triage}"
            );

            let semantic = semantic_tail(&digest, "## Semantic Corpus Triage");
            for failed in ["session-01", "session-02", "session-03"] {
                assert!(
                    !semantic.contains(failed),
                    "the failed session {failed} appears nowhere in the semantic sections: {semantic}"
                );
            }

            let _ = fs::remove_dir_all(&root);
            return;
        }

        let stderr = classifier_warning_child_stderr(NAME);
        let warnings = warning_lines(&stderr);
        assert!(
            warnings.is_empty(),
            "a partial classifier failure emits no warning line: {stderr}"
        );
    }

    /// Edge-case table: an otherwise successful item missing one question
    /// answer, or carrying the wrong answer kind, is excluded like an Err item;
    /// no locus or score is defaulted and classification continues.
    #[test]
    fn when_answer_missing_or_wrong_kind_given_otherwise_successful_item_then_excludes_that_session_without_defaulting()
     {
        let root = scratch_dir("classifier-malformed-answers");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 8);
        let runner = scripted_responder(|name| match name {
            "session-01" => {
                let mut answers = classification_answers(0.10, "plan_scope", 5.0);
                answers.remove("failure_locus");
                classified_response(answers, 10)
            }
            "session-02" => {
                let mut answers = classification_answers(0.10, "code_gate", 5.0);
                answers.insert(
                    "diagnostic_value".to_string(),
                    crate::llm::decisions::DecisionAnswer::Bool { probability: 0.5 },
                );
                classified_response(answers, 10)
            }
            "session-03" => {
                let mut answers = classification_answers(0.10, "provider_tool", 5.0);
                answers.insert(
                    "failure_locus".to_string(),
                    crate::llm::decisions::DecisionAnswer::Score {
                        score: 3.0,
                        confidence: 1.0,
                    },
                );
                classified_response(answers, 10)
            }
            "session-04" => classified_response(classification_answers(0.10, "healthy", 1.0), 10),
            "session-05" => {
                classified_response(classification_answers(0.10, "plan_scope", 5.0), 10)
            }
            "session-06" => classified_response(classification_answers(0.10, "code_gate", 4.0), 10),
            "session-07" => {
                classified_response(classification_answers(0.10, "provider_tool", 3.0), 10)
            }
            "session-08" => {
                classified_response(classification_answers(0.10, "context_compaction", 2.0), 10)
            }
            other => panic!("the fixture scripts an answer for {other}"),
        });
        let config = scripted_classifier_config(runner, None);
        let digest =
            render_enriched_diagnostic_digest(&DiagnoseTarget::Corpus(corpus.clone()), &config)
                .expect("malformed answers never abort the enriched digest");

        let triage = semantic_section(&digest, "## Semantic Corpus Triage");
        assert!(
            has_line(triage, "- Classified sessions: 5"),
            "the three malformed responses are excluded, not defaulted: {triage}"
        );
        assert!(
            has_line(triage, "- healthy: 1"),
            "a missing locus is not defaulted to healthy: {triage}"
        );
        for (locus, count) in [
            ("plan_scope", 1),
            ("code_gate", 1),
            ("provider_tool", 1),
            ("context_compaction", 1),
        ] {
            assert!(
                has_line(triage, &format!("- {locus}: {count}")),
                "the {locus} count excludes the malformed responses: {triage}"
            );
        }
        assert!(
            !has_line(triage, "- ticket_slicing: 0"),
            "a zero-count locus never gets its own line: {triage}"
        );
        assert!(
            has_line(triage, "- Jeff input tokens: 50"),
            "the malformed responses contribute no tokens: {triage}"
        );

        let semantic = semantic_tail(&digest, "## Semantic Corpus Triage");
        for excluded in ["session-01", "session-02", "session-03"] {
            assert!(
                !semantic.contains(excluded),
                "the excluded session {excluded} appears nowhere in the semantic sections: {semantic}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Boundary: when every session's state cannot be built there is no batch
    /// to fail, so the deterministic digest renders with zero requests and no
    /// warning.
    #[test]
    fn when_no_session_state_can_be_built_given_all_corrupt_then_returns_plain_digest_with_no_requests_and_no_warning()
     {
        const NAME: &str = "when_no_session_state_can_be_built_given_all_corrupt_then_returns_plain_digest_with_no_requests_and_no_warning";

        if std::env::var_os(CLASSIFIER_WARNING_CHILD).is_some() {
            let root = scratch_dir("classifier-zero-states");
            let corpus = root.join("corpus");
            for index in 1..=8 {
                let session = corpus.join(format!("session-{index:02}"));
                fs::create_dir_all(&session).expect("the corrupt session should be creatable");
                fs::write(session.join(METRICS_FILE_NAME), b"{ not valid json")
                    .expect("the corrupt metrics document should persist");
            }
            let transport = scripted_classifier_transport(|_| {
                panic!("a corpus with no classifiable state must never be sent")
            });
            let config = scripted_jeff_config(Arc::clone(&transport));
            let target = DiagnoseTarget::Corpus(corpus.clone());

            let plain = render_diagnostic_digest(&target).expect("the plain digest renders");
            let digest = render_enriched_diagnostic_digest(&target, &config)
                .expect("zero classifiable states returns without a caller error");
            assert_eq!(
                digest, plain,
                "zero classifiable states returns the deterministic digest byte for byte"
            );
            assert!(
                transport.requests().is_empty(),
                "there is no batch to send when no state can be built"
            );

            let _ = fs::remove_dir_all(&root);
            return;
        }

        let stderr = classifier_warning_child_stderr(NAME);
        let warnings = warning_lines(&stderr);
        assert!(
            warnings.is_empty(),
            "zero classifiable states emits no warning line: {stderr}"
        );
    }

    /// One recursive snapshot of a directory tree: every entry's relative path,
    /// with a file's exact bytes and `None` for a directory, so a test can
    /// assert that rendering created, modified or deleted nothing.
    fn corpus_snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn walk(root: &Path, dir: &Path, snapshot: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            let mut entries: Vec<_> = fs::read_dir(dir)
                .expect("the snapshot root should be readable")
                .map(|entry| entry.expect("every snapshot entry should be readable"))
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                let relative = path
                    .strip_prefix(root)
                    .expect("every snapshot entry is beneath the root")
                    .to_path_buf();
                if entry
                    .file_type()
                    .expect("the snapshot entry type should be readable")
                    .is_dir()
                {
                    snapshot.insert(relative, None);
                    walk(root, &path, snapshot);
                } else {
                    snapshot.insert(
                        relative,
                        Some(fs::read(&path).expect("every snapshot file should be readable")),
                    );
                }
            }
        }

        let mut snapshot = BTreeMap::new();
        walk(root, root, &mut snapshot);
        snapshot
    }

    /// Core entry-point behavior and invariant: enrichment over a corpus on
    /// disk is read-only, whether every classifier item succeeds, only some do,
    /// or every one fails, and it leaves application state alone too.
    #[test]
    fn when_corpus_enriched_given_success_partial_or_total_classifier_failure_then_leaves_every_corpus_file_unchanged()
     {
        let root = scratch_dir("enrichment-read-only");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        fs::write(corpus.join("session-01").join("plan.md"), "# Plan\n")
            .expect("the handoff artifact should persist");
        let state = root.join(".ejaj").join("current");
        fs::create_dir_all(&state).expect("the application state should be creatable");
        fs::write(state.join("state.json"), "{\"kept\":true}")
            .expect("the application state should persist");
        let target = DiagnoseTarget::Corpus(corpus.clone());
        let before = corpus_snapshot(&root);

        let success = scripted_classifier_config(
            scripted_classifier(&[
                ("session-01", (0.10, "healthy", 1.0, 10)),
                ("session-02", (0.10, "healthy", 1.0, 10)),
                ("session-03", (0.10, "healthy", 1.0, 10)),
                ("session-04", (0.10, "healthy", 1.0, 10)),
                ("session-05", (0.10, "healthy", 1.0, 10)),
                ("session-06", (0.10, "healthy", 1.0, 10)),
                ("session-07", (0.10, "healthy", 1.0, 10)),
                ("session-08", (0.10, "healthy", 1.0, 10)),
            ]),
            None,
        );
        let successful = render_enriched_diagnostic_digest(&target, &success)
            .expect("the successful classifier renders");
        assert!(
            successful.contains("## Semantic Corpus Triage"),
            "a successful batch enriches the digest: {successful}"
        );
        assert_eq!(
            corpus_snapshot(&root),
            before,
            "a successful enrichment leaves every corpus and application-state entry unchanged"
        );

        let partial = scripted_classifier_config(
            scripted_responder(|name| {
                if name < "session-05" {
                    Err("the classifier refused this session".to_string())
                } else {
                    classified_response(classification_answers(0.10, "plan_scope", 4.0), 10)
                }
            }),
            None,
        );
        let partly = render_enriched_diagnostic_digest(&target, &partial)
            .expect("a partly failing classifier renders");
        assert!(
            has_line(
                semantic_section(&partly, "## Semantic Corpus Triage"),
                "- Classified sessions: 4"
            ),
            "only the successful half is classified: {partly}"
        );
        assert_eq!(
            corpus_snapshot(&root),
            before,
            "a partly failing enrichment leaves every corpus and application-state entry unchanged"
        );

        let total = scripted_classifier_config(
            scripted_responder(|_| Err("the classifier refused every session".to_string())),
            None,
        );
        let degraded = render_enriched_diagnostic_digest(&target, &total)
            .expect("a totally failing classifier still renders");
        assert!(
            !degraded.contains("## Semantic Corpus Triage"),
            "a total classifier failure degrades to the deterministic digest: {degraded}"
        );
        assert_eq!(
            corpus_snapshot(&root),
            before,
            "a totally failing enrichment leaves every corpus and application-state entry unchanged"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Edge-case table: a session whose metrics document carries a schema
    /// version other than the current one is unusable exactly as the
    /// deterministic path treats it, while the production writer still stamps
    /// version two.
    #[test]
    fn when_session_carries_other_schema_version_given_enrichment_then_skips_session_and_keeps_written_version_at_two()
     {
        let root = scratch_dir("enrichment-other-schema");
        let corpus = root.join("corpus");
        write_classified_sessions(
            &corpus,
            &[
                ("session-01", TerminalOutcome::Complete),
                ("session-02", TerminalOutcome::Complete),
                ("session-03", TerminalOutcome::Complete),
                ("session-04", TerminalOutcome::Complete),
                ("session-05", TerminalOutcome::Complete),
                ("session-06", TerminalOutcome::Complete),
                ("session-07", TerminalOutcome::Complete),
                ("session-08", TerminalOutcome::Complete),
            ],
        );
        let mut other_schema = base_session("implement", TerminalOutcome::Complete, 1_500);
        other_schema.schema_version = 1;
        write_session_metrics(&corpus, "session-03", &other_schema);

        let config = scripted_classifier_config(
            scripted_responder(|name| {
                assert_ne!(
                    name, "session-03",
                    "a session with another schema version never reaches the classifier"
                );
                classified_response(classification_answers(0.10, "plan_scope", 4.0), 10)
            }),
            None,
        );
        let target = DiagnoseTarget::Corpus(corpus.clone());
        let digest = render_enriched_diagnostic_digest(&target, &config)
            .expect("an unusable session never aborts enrichment");
        let triage = semantic_section(&digest, "## Semantic Corpus Triage");
        assert!(
            has_line(triage, "- Classified sessions: 7"),
            "the other-schema session is skipped: {digest}"
        );
        assert!(
            !triage.contains("session-03"),
            "the skipped session appears nowhere in the semantic triage: {digest}"
        );
        assert!(
            has_line(
                table_section(&digest),
                "| session-03 | unusable | 0 | 0 | 0 |"
            ),
            "the deterministic table treats the other-schema session as unusable: {digest}"
        );

        assert_eq!(
            METRICS_SCHEMA_VERSION, 2,
            "the metrics schema contract remains version two"
        );
        let written_dir = root.join(".ejaj").join("written");
        let metrics = RunMetrics {
            schema_version: METRICS_SCHEMA_VERSION,
            mode: "implement".to_string(),
            terminal_outcome: TerminalOutcome::Complete,
            elapsed_ms: 1_500,
            ..RunMetrics::default()
        };
        assert!(
            persist_run_metrics(&root, Path::new(".ejaj/written"), &metrics)
                .expect("the metrics writer succeeds"),
            "the metrics writer persists beneath the exact .ejaj component"
        );
        let written = fs::read(written_dir.join(METRICS_FILE_NAME))
            .expect("the written metrics document is readable");
        let value: serde_json::Value =
            serde_json::from_slice(&written).expect("the written metrics document is JSON");
        assert_eq!(
            value["schema_version"], 2,
            "the written metrics schema version remains two"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Regression: rendering the diagnostic document over a preexisting small
    /// corpus still produces the unchanged deterministic output, with no
    /// semantic sections and one trailing newline.
    #[test]
    fn when_diagnose_digest_rendered_given_preexisting_corpus_then_output_remains_unchanged() {
        let root = scratch_dir("diagnose-digest-regression");
        let corpus = root.join("corpus");
        write_complete_sessions(&corpus, 2);
        let target = DiagnoseTarget::Corpus(corpus.clone());
        let config = scripted_classifier_config(
            scripted_responder(|_| {
                panic!("a corpus below the batch floor must never reach the classifier")
            }),
            None,
        );

        let digest = render_enriched_diagnostic_digest(&target, &config)
            .expect("the preexisting small corpus digest renders");

        assert!(
            digest.starts_with(
                "2 runs analyzed, 0 metrics files skipped\n\n# ejaj Execution Metrics\n"
            ),
            "the scorecard preamble and heading are unchanged: {digest}"
        );
        assert!(
            has_line(&digest, "| implement | 2 | 2 | 100.0% |"),
            "the known mode row is unchanged: {digest}"
        );
        assert_eq!(
            table_section(&digest),
            concat!(
                "## Recent & Incomplete Sessions\n",
                "\n",
                "| Session | Outcome | Steps | Tool Failures | Compactions |\n",
                "| --- | --- | --- | --- | --- |\n",
                "| session-01 | complete | 0 | 0 | 0 |\n",
                "| session-02 | complete | 0 | 0 | 0 |\n",
            ),
            "the session table is unchanged: {digest}"
        );
        assert!(
            !digest.contains("## Semantic Corpus Triage"),
            "a corpus below the batch floor carries no semantic sections: {digest}"
        );
        assert_eq!(
            trailing_newline_count(&digest),
            1,
            "the unchanged digest still ends with exactly one trailing newline: {digest}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn when_corpus_report_rendered_given_every_summary_rejection_category_then_counts_each_wire_label()
     {
        let root = scratch_dir("summary-rejection-labels");
        let corpus = root.join("corpus");
        let mut metrics = base_session("mid", TerminalOutcome::Complete, 900);
        metrics.summary = Some(SummaryMetrics {
            outcome: SummaryOutcome::Accepted,
            candidates_generated: 10,
            accepted: true,
            rejected_candidates: vec![
                SummaryRejectionCategory::Empty,
                SummaryRejectionCategory::MarkdownFence,
                SummaryRejectionCategory::GeneratedTicketId,
                SummaryRejectionCategory::RefsFooter,
                SummaryRejectionCategory::EmptyBody,
                SummaryRejectionCategory::InvalidFooter,
                SummaryRejectionCategory::MissingBlankLine,
                SummaryRejectionCategory::LineOverLimit,
                SummaryRejectionCategory::InvalidHeaderOrPreamble,
            ],
            elapsed_ms: 50,
        });
        write_session_metrics(&corpus, "session-01", &metrics);

        let report = render_corpus_report(&corpus).expect("the corpus report renders");
        for label in [
            "empty",
            "markdown_fence",
            "generated_ticket_id",
            "refs_footer",
            "empty_body",
            "invalid_footer",
            "missing_blank_line",
            "line_over_limit",
            "invalid_header_or_preamble",
        ] {
            assert!(
                has_line(&report, &format!("| {label} | 1 |")),
                "expected summary rejection row for {label}: {report}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract: a pre-change version-2 metrics document without the additive
    /// dirty-handling field still decodes, with no dirty handling.
    #[test]
    fn when_reading_metrics_given_version_two_without_dirty_handling_then_decodes_with_none() {
        let document = r#"{
            "schema_version": 2,
            "mode": "mid",
            "provider_models": {},
            "terminal_outcome": "complete",
            "elapsed_ms": 1234,
            "plan_interview": {"turns": 0, "elapsed_ms": 0},
            "http_requests": 0,
            "http_retries": 0,
            "queue_rounds": [],
            "transition_gate": {"runs": 0, "failures": 0, "elapsed_ms": 0},
            "review_rounds": [],
            "provider_roles": []
        }"#;
        let metrics: RunMetrics = serde_json::from_str(document)
            .expect("a pre-change version-2 document must still decode");
        assert_eq!(metrics.schema_version, 2);
        assert_eq!(metrics.dirty_handling, None);
    }

    /// Edge-case table: dirty-handling counts appear together only when at
    /// least one analyzed run carries the field; a corpus with none adds no
    /// dirty-handling heading or labels.
    #[test]
    fn when_rendering_scorecard_given_dirty_handling_counts_then_shows_them_only_when_present() {
        let root = scratch_dir("scorecard-dirty-handling");

        let with_counts = root.join("with-counts");
        let mut continued = base_session("mid", TerminalOutcome::Complete, 100);
        continued.dirty_handling = Some(DirtyHandling::Continued);
        let mut restored = base_session("mid", TerminalOutcome::Complete, 100);
        restored.dirty_handling = Some(DirtyHandling::StashedRestored);
        let mut left = base_session("mid", TerminalOutcome::Complete, 100);
        left.dirty_handling = Some(DirtyHandling::StashedLeft);
        write_session_metrics(&with_counts, "a-continued", &continued);
        write_session_metrics(&with_counts, "b-restored", &restored);
        write_session_metrics(&with_counts, "c-left", &left);
        let report = render_corpus_report(&with_counts).expect("the corpus renders");
        let section = report_section(&report, "## Dirty Handling");
        assert!(
            has_line(section, "| continued | 1 |"),
            "expected the continued count: {section}"
        );
        assert!(
            has_line(section, "| stashed-restored | 1 |"),
            "expected the stashed-restored count: {section}"
        );
        assert!(
            has_line(section, "| stashed-left | 1 |"),
            "expected the stashed-left count: {section}"
        );

        let one_label = root.join("one-label");
        let mut only_restored = base_session("mid", TerminalOutcome::Complete, 100);
        only_restored.dirty_handling = Some(DirtyHandling::StashedRestored);
        write_session_metrics(&one_label, "a-restored", &only_restored);
        let single = render_corpus_report(&one_label).expect("the corpus renders");
        let single_section = report_section(&single, "## Dirty Handling");
        for line in [
            "| continued | 0 |",
            "| stashed-restored | 1 |",
            "| stashed-left | 0 |",
        ] {
            assert!(
                has_line(single_section, line),
                "expected {line:?} in the dirty-handling table: {single_section}"
            );
        }

        let without = root.join("without-counts");
        write_session_metrics(
            &without,
            "a-plain",
            &base_session("mid", TerminalOutcome::Complete, 100),
        );
        let plain = render_corpus_report(&without).expect("the corpus renders");
        assert_eq!(
            plain.lines().next(),
            Some("1 runs analyzed, 0 metrics files skipped")
        );
        assert!(
            !plain.contains("## Dirty Handling"),
            "a corpus with no dirty-handling run adds no section: {plain}"
        );
        for label in ["continued", "stashed-restored", "stashed-left"] {
            assert!(
                !plain.contains(label),
                "a corpus with no dirty-handling run adds no {label} label: {plain}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
