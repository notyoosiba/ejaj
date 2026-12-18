//! The pipeline: the sequence `main` used to run inline after a handoff.
//!
//! This is the only place the agents are composed. [`Pipeline`] owns the plan
//! agent for the life of the process; one [`Pipeline::ask`] drives one REPL
//! line all the way through: the plan interview's `ask`, the plan handoff write,
//! one fresh spec pass, the spec handoff write, one fresh tickets pass, the
//! ticket writes, one fresh triage pass over the original draft set, the ticket
//! queue over the fresh code agent -- but only when the validated triage report
//! marks every draft ticket ready -- then a bounded review loop: one review of
//! that queue, and, whenever a review reports fix tickets, one more queue round
//! over exactly those fix tickets followed by the next review. At most three
//! review-generated fix queues run, each followed by its own review, so the run
//! reaches at most four reviews; any passing review ends the loop, and a queue
//! that stops or drains incomplete ends the run without another review. Finally,
//! after every queue outcome, one fresh summary pass over the report that very
//! invocation generated. The return value tells `main` what to do next -- keep
//! the REPL going, exit, or report a failure.
//!
//! Every one of those phases is timed around its own call: each plan ask, the
//! spec, tickets and triage passes, every queue round, every review round and
//! the summary pass reports one additive elapsed line as soon as that call
//! returns, whatever it returned. The queue and review rounds carry one-based
//! round numbers. Separately, post-handoff runs record whole-run and plan
//! interview durations in best-effort metrics; those timings add no phase line.
//!
//! The library owns no artifact-directory policy and never exits: the directory
//! is a parameter and every failure is reported to the caller, which owns the
//! console error line and the process exit.

use crate::Config;
use crate::git;
use crate::loops::{FailureKind, InvocationContext, plan, review, spec, summary, tickets, triage};

/// Whether one non-handoff outcome is an unattended early stop the pipeline
/// retries once in a fresh session.
fn retries_after_unattended_stop(kind: Option<FailureKind>) -> bool {
    matches!(
        kind,
        None | Some(FailureKind::Malformed | FailureKind::StepLimit | FailureKind::ContextGuard)
    )
}

/// One unattended pass run: its final outcome plus the retry evidence a pass
/// record needs. The first-attempt reason is retained only when a fresh-session
/// retry actually ran, so a non-eligible failure never fabricates one.
struct RetriedOutcome<O> {
    outcome: O,
    retried: bool,
    first_attempt_failure: Option<String>,
}

/// Run one pass attempt and, after an eligible unattended early stop, one
/// fresh-session retry. Both attempts run inside the caller's single timed
/// closure; `stopped` maps a non-handoff outcome to its failure kind, with
/// `None` standing for `TurnEnd`.
fn attempt_with_fresh_session_retry<O>(
    pass: &str,
    mut attempt: impl FnMut() -> O,
    stopped: impl Fn(&O) -> Option<Option<FailureKind>>,
) -> RetriedOutcome<O> {
    let first = attempt();
    let Some(kind) = stopped(&first) else {
        return RetriedOutcome {
            outcome: first,
            retried: false,
            first_attempt_failure: None,
        };
    };
    if !retries_after_unattended_stop(kind) {
        return RetriedOutcome {
            outcome: first,
            retried: false,
            first_attempt_failure: None,
        };
    }
    let reason = match kind {
        Some(kind) => format!("ended early ({})", kind.label()),
        None => "ended its turn".to_string(),
    };
    let _ = status::shared().stderr_log(&format!(
        "[WARN] {pass} {reason}; the next attempt is a fresh-session retry."
    ));
    RetriedOutcome {
        outcome: attempt(),
        retried: true,
        first_attempt_failure: Some(reason),
    }
}
use crate::metrics::{
    DirtyHandling, PassMetrics, PassOutcome, PlanInterviewMetrics, QueueRoundOutcome,
    QueueRoundRecord, ReviewRoundMetrics, ReviewRoundOutcome, RunMetrics, SummaryMetrics,
    TerminalOutcome, TransitionGateMetrics, TriageMetrics, collect_trajectory_usage, duration_ms,
    persist_run_metrics,
};
use crate::orchestrator;
use crate::plan_document::Plan;
use crate::review::{ReviewReport, render_reviews};
use crate::specification::Specification;
use crate::status::{self, OutputCoordinator, OutputSink};
use crate::tickets::{Ticket, TicketSet};
use crate::timing::{Clock, MonotonicClock, measured_with};
use crate::triage::{TRIAGE_ARTIFACT, TriageReport, TriageState};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Upper bound on review-generated fix queue rounds in one [`Pipeline::ask`]:
/// each of these rounds runs a review pass, queues the fix set that review
/// emitted, runs the queue, and then reviews again.
pub const MAX_FIX_QUEUE_ROUNDS: usize = 9;
/// Upper bound on review passes in one [`Pipeline::ask`]: the review of the
/// original queue plus one review after each review-generated fix queue round,
/// so the last permitted fix set is followed by the tenth review that can pass
/// the run.
pub const MAX_REVIEW_ROUNDS: usize = MAX_FIX_QUEUE_ROUNDS + 1;
/// Consecutive review rounds (or transition-gate attempts) that may fail on
/// the same finding or target before the circuit breaker stops the loop.
pub const MAX_STALLED_REVIEW_ROUNDS: usize = 3;

/// What the user chose for a dirty working tree before a run starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyPolicy {
    /// Stash the visible changes before the run starts.
    Stash,
    /// Let the visible changes ride along with the run.
    Continue,
    /// Abort the run with the fatal preflight failure.
    Abort,
}

/// What the REPL should do after one [`Pipeline::ask`].
#[derive(Debug)]
pub enum Step {
    /// Back at `plan>>`: nothing handed off this line, or the run ended without
    /// resolving every ticket.
    Retry,
    /// The queue resolved every ticket: the only step that claims success, and
    /// the REPL then exits.
    Complete,
    /// Git could not record the run, or the run could not start: the one fatal
    /// result every Git failure arrives as. `stage` names the operation that
    /// failed -- `"preflight"` for the status read that begins every
    /// invocation, before any agent is asked anything or any artifact is
    /// written; `"branch-detection"` for the current/default branch identity
    /// read that decides how the run is recorded (including a detached HEAD, a
    /// non-branch target, or a missing, unreadable, dangling or out-of-prefix
    /// `origin/HEAD`); `"branch"` for the summary-branch uniqueness query and
    /// the branch creation; `"stash"` for saving the run's visible changes with an
    /// untracked-including stash and verifying the new entry; `"switch"` for
    /// switching to the default branch; `"pull"` for the fast-forward-only
    /// update of that branch; `"stash-pop"` for reapplying the saved changes;
    /// `"stage"` for the `git add --all` that stages the whole working tree;
    /// `"commit"` for the commit that follows it; and `"push"` for the
    /// non-overwriting publication of the summary branch -- and `reason` is
    /// Git's own diagnostic, or the readable placeholder when Git wrote no
    /// stderr, or the readable status preflight needed and could not get. This
    /// is fatal at every stage: a run whose root could not be preflighted, a run
    /// whose branch identity could not be read, a default-branch run whose save,
    /// switch, pull, branch query, branch creation, reapply, stage, commit or
    /// push could not complete, and a run whose changes were not committed, all
    /// never report completion. No failed stage rolls anything back.
    GitFailed { stage: &'static str, reason: String },
    /// A handoff document could not be written. `artifact` is `"plan"`, `"spec"`,
    /// `"ticket"`, `"triage"`, `"review"` or `"change-summary"`.
    WriteFailed {
        artifact: &'static str,
        error: io::Error,
    },
    /// The summary phase produced no usable summary. The queue might have
    /// resolved, drained or stopped; either way no change summary exists, and
    /// this is fatal rather than a recoverable `Retry`. `reason` names what was
    /// wrong -- an agent failure, or an answer the format refused.
    SummaryFailed { reason: String },
    /// The working tree is dirty before any agent request or artifact write.
    /// `summary` is the grouped, 200-entry-capped view of the visible changes;
    /// `changes` is the full untruncated porcelain output; `stash_available` is
    /// false on an unborn HEAD where stashing is impossible.
    NeedsDirtyChoice {
        summary: String,
        changes: String,
        stash_available: bool,
    },
}

/// The five agents composed into one run. The plan agent's transcript lives for
/// the whole process; each spec pass and each tickets pass is fresh, the code
/// agent is driven only by the queue -- one ticket per fresh transcript -- and
/// the summary pass runs once, in its own transcript, after the queue.
/// A needs-info triage stop whose clarification turn is owed after the run
/// finalizes: the plan, the full report and the draft set it gates.
struct TriageClarification {
    plan: Plan,
    report: TriageReport,
    set: TicketSet,
}

pub struct Pipeline {
    config: Config,
    scope: String,
    /// The one directory the run is anchored to: the project root the process
    /// resolved. Every invocation reads this root's Git status before it does
    /// anything else, so no agent is ever asked anything while the tree the
    /// run would change is not clean.
    root: PathBuf,
    plan_agent: plan::Session,
    /// Whether an earlier invocation on this pipeline instance reached the
    /// queue and returned `Step::Retry` without committing its working-tree
    /// changes.
    dirty_from_retry: bool,
    /// The explicit dirty-tree policy, configured through
    /// [`Pipeline::with_dirty_policy`].
    dirty_policy: Option<DirtyPolicy>,
    /// Whether a chosen `Continue` dirty episode is still live.
    dirty_episode: bool,
    /// The visible paths captured for disclosure when `Continue` was chosen.
    preexisting_paths: Vec<String>,
    /// The retained entry identity of a preflight stash, when one was taken
    /// by this run and has not yet been popped or left at its exit.
    preflight_stash: Option<String>,
    /// How this run is known to have handled a dirty tree before it started,
    /// set by the preflight-stash pop hook at the run's exit; None until
    /// then and for a clean-start run.
    dirty_handling: Option<DirtyHandling>,
    /// The one successful typed specification handoff retained for a later
    /// exactly-equal plan on an eligible clean retry, together with the plan
    /// that produced it. Private to this pipeline instance: it is never
    /// persisted or shared.
    specification_cache: Option<(Plan, Specification)>,
    /// The monotonic source every measured run interval reads.
    clock: Box<dyn Clock>,
    /// The first plan ask's clock reading after preflight, or `None` when no
    /// post-handoff run is in flight.
    run_started: Option<Duration>,
    /// The plan interview's accumulated ask intervals across pre-handoff
    /// retries on this pipeline.
    plan_elapsed: Duration,
    /// The plan interview's accumulated nonblank sent turns.
    plan_turns: u64,
    /// The spec pass's measurements for the current post-handoff run.
    spec_metrics: Option<PassMetrics>,
    /// The tickets pass's measurements for the current post-handoff run.
    tickets_metrics: Option<PassMetrics>,
    /// The triage pass's measurements for the current post-handoff run.
    triage_metrics: Option<TriageMetrics>,
    /// The ordered queue-round records for the current post-handoff run.
    queue_rounds: Vec<QueueRoundRecord>,
    /// The ordered review-round records for the current post-handoff run.
    review_rounds: Vec<ReviewRoundMetrics>,
    /// The transition-gate aggregate for the current post-handoff run.
    transition_gate_metrics: TransitionGateMetrics,
    /// The summary pass's convergence measurements for the current run, when
    /// the pass was reached.
    summary_metrics: Option<SummaryMetrics>,
    /// The phase that explains the current run's retry terminal outcome.
    run_terminal_detail: Option<String>,
    pending_clarification: Option<TriageClarification>,
}

/// Finish one measured queue round: report the existing total and residual
/// elapsed lines, then attach the same attribution to the returned result's
/// metrics.
///
/// The lines are exactly the two the queue has always emitted -- the round's
/// total first and its residual overhead second, once each, under the existing
/// labels -- and nothing else is timed: no line is added for a model attempt, an
/// executed tool, a verification gate or a transition gate. The residual is the
/// part of the same measured interval not attributed to a contributor, with a
/// saturating subtraction, so an interval shorter than its parts reports zero
/// rather than wrapping.
///
/// The attached values come from the same accumulator and the same measured
/// interval as the lines, floored to whole milliseconds by the breakdown, so the
/// structured metrics can never disagree with the reported overhead by more than
/// the floored fraction. A failed informational write changes neither the result
/// nor the control flow.
fn finish_timed_queue_round<R: crate::timing::Reporter + ?Sized>(
    reporter: &mut R,
    queue_round: usize,
    contributions: &crate::timing::QueueContributions,
    elapsed: Duration,
    mut result: orchestrator::QueueResult,
) -> orchestrator::QueueResult {
    let total_label = format!("ticket-queue round {queue_round}");
    reporter.report(&total_label, elapsed);
    let overhead_label = format!("ticket-queue round {queue_round} overhead");
    reporter.report(&overhead_label, contributions.residual(elapsed));
    result.metrics.timing = contributions.breakdown(elapsed);
    result
}

/// Maximum number of visible-change entries rendered in the dirty-choice
/// summary before the remaining entries collapse into one `+N more` line.
const DIRTY_SUMMARY_MAX_ENTRIES: usize = 200;

/// Render the grouped, deterministic view of a non-empty porcelain status.
///
/// Each entry is classified untracked (`??`), else staged, else unstaged. The
/// non-empty groups are rendered in staged, unstaged, untracked order with
/// their full counts, preserving porcelain order within each group, and at
/// most [`DIRTY_SUMMARY_MAX_ENTRIES`] entry lines are shown before one
/// `+N more` line.
fn grouped_dirty_summary(changes: &str) -> String {
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();
    for entry in changes.lines().filter(|line| !line.is_empty()) {
        if entry.starts_with("??") {
            untracked.push(entry);
        } else if entry.starts_with(' ') {
            unstaged.push(entry);
        } else {
            staged.push(entry);
        }
    }
    let total = staged.len() + unstaged.len() + untracked.len();
    let mut lines = Vec::new();
    let mut shown = 0usize;
    for (label, entries) in [
        ("staged", staged),
        ("unstaged", unstaged),
        ("untracked", untracked),
    ] {
        if entries.is_empty() {
            continue;
        }
        lines.push(format!("{label} ({}):", entries.len()));
        for entry in entries {
            if shown >= DIRTY_SUMMARY_MAX_ENTRIES {
                break;
            }
            lines.push(entry.to_string());
            shown += 1;
        }
    }
    if total > shown {
        lines.push(format!("+{} more", total - shown));
    }
    lines.join("\n")
}

/// The staged Git failure shape a preflight status read reports.
fn git_failure_step(failure: git::GitFailure) -> Step {
    Step::GitFailed {
        stage: failure.stage,
        reason: failure.reason,
    }
}

impl Pipeline {
    /// Seed the plan agent and hold the config, the scope and the project root
    /// the spec and tickets passes and the queue need. They each own their own
    /// copies of the config; the root is kept so that every `ask` can prove the
    /// tree this run would change is clean before any agent is asked anything.
    pub fn new(config: &Config, scope: &str, root: impl AsRef<Path>) -> Pipeline {
        Pipeline::new_with_clock(config, scope, root, Box::new(MonotonicClock::new()))
    }

    /// The same pipeline with an injected monotonic clock. Production always
    /// routes through the monotonic clock; a deterministic test stand-in makes
    /// the measured run and plan intervals assertable.
    pub(crate) fn new_with_clock(
        config: &Config,
        scope: &str,
        root: impl AsRef<Path>,
        clock: Box<dyn Clock>,
    ) -> Pipeline {
        Pipeline {
            config: config.clone(),
            scope: scope.to_string(),
            root: root.as_ref().to_path_buf(),
            plan_agent: plan::Session::new(config, scope),
            dirty_from_retry: false,
            dirty_policy: None,
            dirty_episode: false,
            preexisting_paths: Vec::new(),
            preflight_stash: None,
            dirty_handling: None,
            specification_cache: None,
            clock,
            run_started: None,
            plan_elapsed: Duration::ZERO,
            plan_turns: 0,
            spec_metrics: None,
            tickets_metrics: None,
            triage_metrics: None,
            queue_rounds: Vec::new(),
            review_rounds: Vec::new(),
            transition_gate_metrics: TransitionGateMetrics::default(),
            summary_metrics: None,
            run_terminal_detail: None,
            pending_clarification: None,
        }
    }

    /// Configure the explicit dirty-tree policy for this pipeline.
    pub fn with_dirty_policy(mut self, policy: DirtyPolicy) -> Self {
        self.dirty_policy = Some(policy);
        self
    }

    /// Apply the user's answer to a recoverable dirty-tree preflight step.
    ///
    /// `Abort` reproduces the exact fatal preflight failure the strict
    /// preflight used to return. `Stash` saves the visible tree under a
    /// preflight stash and retains the new entry identity for this run.
    /// `Continue` captures the pre-existing visible paths and admits the dirty
    /// episode for this run and the following runs while it persists.
    pub fn apply_dirty_choice(&mut self, choice: DirtyPolicy, changes: &str) -> Result<(), Step> {
        match choice {
            DirtyPolicy::Abort => Err(Step::GitFailed {
                stage: "preflight",
                reason: git::dirty_preflight_reason(&self.root, changes),
            }),
            DirtyPolicy::Stash => self.apply_stash_choice(),
            DirtyPolicy::Continue => self.apply_continue_choice(),
        }
    }

    /// Save the visible tree under the preflight stash and retain the new
    /// entry identity for the rest of this run.
    fn apply_stash_choice(&mut self) -> Result<(), Step> {
        let identity = git::preflight_stash(&self.root).map_err(git_failure_step)?;
        self.preflight_stash = Some(identity);
        Ok(())
    }

    /// Capture the pre-existing visible paths and set the dirty-episode flag
    /// together, so re-asks and following runs proceed leniently only while
    /// that captured episode persists.
    fn apply_continue_choice(&mut self) -> Result<(), Step> {
        let paths = git::visible_paths(&self.root).map_err(git_failure_step)?;
        self.preexisting_paths = paths;
        self.dirty_episode = true;
        Ok(())
    }

    /// Drive one REPL line: project-root preflight → plan interview → plan
    /// handoff write → spec pass → spec handoff write → tickets pass → ticket
    /// writes → triage pass → ticket queue. `dir` is the directory every
    /// artifact lands in; it is created only when an artifact is actually
    /// written.
    ///
    /// Each phase call is wrapped on its own, so one line reports every
    /// invocation that actually happened: the plan ask is timed per REPL line,
    /// each queue round and each review round carries its own one-based number,
    /// the summary pass covers its whole generation -- a correction inside the
    /// pass included -- and every returned outcome, not only a handoff, reports
    /// the line of the phase it came from.
    pub fn ask(&mut self, input: &str, dir: &Path) -> Step {
        // The first operation of every invocation, before the plan agent is
        // asked anything and before the first artifact write: the root this run
        // is anchored to must have a clean working tree. A run that began over
        // someone else's uncommitted work could not tell its own changes from
        // theirs -- and a status that cannot be read is a failure too, never an
        // empty, clean-looking one. The failure arrives in the same staged shape
        // as the staging and the commit that record a finished run, so every
        // fatal Git failure reaches the caller as one result, distinguished only
        // by the stage it names.
        if let Err(step) = self.preflight_root() {
            return step;
        }

        if self.run_started.is_none() {
            self.run_started = Some(self.clock.now());
        }

        let plan = match self.plan_handoff(input, dir) {
            Ok(plan) => plan,
            Err(step) => {
                self.pop_preflight_stash(false, !matches!(step, Step::GitFailed { .. }));
                // A pre-handoff exit writes no metrics document, so this run's
                // pop outcome must not leak into the next run.
                self.dirty_handling = None;
                return step;
            }
        };

        // A validated handoff ends the interview. The plan session keeps only
        // its pinned system prompt and one assistant message carrying the typed
        // plan's canonical rendering, so no exploratory turn or handoff tool
        // call can leak into the next plan request. This changes only the
        // in-memory conversation: plan.md and the typed plan are untouched.
        self.plan_agent.accept_handoff(&plan);

        let step = self.run_after_handoff(&plan, dir);
        let recorded = matches!(step, Step::Complete);
        let finalize_failed = matches!(step, Step::GitFailed { .. });
        self.pop_preflight_stash(recorded, !finalize_failed);
        let step = self.finalize_run(dir, step);
        match self.pending_clarification.take() {
            Some(pending) => self.run_triage_clarification(pending, dir),
            None => step,
        }
    }

    /// Drive every phase after a validated plan handoff to its terminal Step.
    /// Every exit from here is post-handoff, so the caller finalizes the run
    /// exactly once around this method.
    fn run_after_handoff(&mut self, plan: &Plan, dir: &Path) -> Step {
        // Each post-handoff run records only the passes it reaches itself.
        self.spec_metrics = None;
        self.tickets_metrics = None;
        self.triage_metrics = None;
        self.queue_rounds.clear();
        self.review_rounds.clear();
        self.transition_gate_metrics = TransitionGateMetrics::default();
        self.summary_metrics = None;
        self.run_terminal_detail = None;
        self.pending_clarification = None;

        // The plan is rendered from the object the plan agent handed over --
        // never the model's raw text -- so `plan.md` parses back into the same
        // typed plan. A write failure is reported before anything is printed.
        if let Err(step) = write_artifact(
            dir,
            "plan.md",
            &plan.to_markdown(),
            "plan",
            "plan written to",
        ) {
            return step;
        }

        let specification = match self.spec_pass(plan, dir) {
            Ok(specification) => specification,
            Err(step) => return step,
        };
        let set = match self.tickets_pass(plan, &specification, dir) {
            Ok(set) => set,
            Err(step) => return step,
        };

        // One file per ticket, in the order the set was emitted, each holding
        // exactly the rendered ticket the queue will hand to the code agent.
        let tickets_dir = dir.join("tickets");
        if let Err(step) = write_tickets(&tickets_dir, &set.tickets) {
            return step;
        }

        let initial_report = match self.triage_pass(plan, &specification, &set, dir) {
            Ok(report) => report,
            Err(step) => return step,
        };

        // One valid initial report decides everything that follows. When every
        // classification already authorizes the queue, the original set runs
        // unchanged and no repair is attempted. A report with at least one
        // ready-for-human finding and no needs-info or wontfix finding is the
        // one repairable shape: the tickets agent gets exactly one chance to
        // correct the set against the same specification, the Markdown ticket
        // artifacts are replaced with that complete set, and one follow-up
        // audit decides whether the repaired set may run. Every other valid
        // report keeps the existing blocked-report retry, and a missing or
        // invalid report keeps the existing no-report retry: neither starts a
        // repair.
        let (set, report) = if authorizes_queue(&initial_report) {
            (set, initial_report)
        } else if repair_eligible(&initial_report) {
            match self.repair_and_audit(
                plan,
                &specification,
                set,
                &initial_report,
                &tickets_dir,
                dir,
            ) {
                Ok(repaired) => repaired,
                Err(step) => return step,
            }
        } else {
            return self.blocked_triage_retry(plan, &initial_report, &set);
        };

        let run = match self.queue_and_review(&specification, set, &report, &tickets_dir, dir) {
            Ok(run) => run,
            Err(step) => return step,
        };
        self.queue_rounds = run.queue_rounds.clone();
        self.review_rounds = run.review_rounds.clone();
        self.transition_gate_metrics = run.transition_gate.clone();
        // The summary phase, exactly once, immediately after the queue/review
        // loop and never before it: one fresh read-only pass over the report
        // content this invocation generated -- `run.report` and
        // `run.review_markdown`, never a reread of files an earlier invocation
        // left behind. The whole pass is one interval: the initial generation,
        // each correction a rejected candidate buys, every tool step in between
        // and the canonicalization are all inside the call this measures.
        let text = match self.summary_pass(&run, dir) {
            Ok(text) => text,
            Err(step) => return step,
        };

        if let Err(step) = write_artifact(
            dir,
            "change-summary.md",
            &text,
            "change-summary",
            "change summary written to",
        ) {
            return step;
        }

        // Only a queue that resolved every ticket and passed its review is
        // recorded; the finalizer reads the current and default branch
        // identities, then stages the whole working tree and creates one
        // ordinary commit whose message is the summary the run just wrote. On a
        // non-default branch that recording stays local. Every other
        // termination keeps its summary artifact and its retryable or fatal
        // step, and runs no Git operation at all.
        if let Err(step) = self.record_run(&run, dir, &text) {
            return step;
        }

        // The summary reaches the console only after the commit that records it
        // succeeded, so a fatal Git failure is never presented as a successful
        // completion.
        self.finish(run, plan, &text)
    }

    /// Pop the retained preflight stash at the run's exit when it is safe to
    /// do so, and record the handling outcome for the metrics document.
    ///
    /// 'recorded' is true exactly for the step that claims completion: such
    /// a run pops only on a clean-after-finalize tree. A run that recorded
    /// nothing pops only when the strict preflight confirms a clean tree; a
    /// tree the run itself dirtied, or one whose status cannot be read, leaves
    /// the entry in place. 'may_pop' is false exactly when recording returned
    /// a Git failure, in which case the pop never runs. Every skip or failed
    /// pop emits exactly one non-fatal stderr notice, clears the retained
    /// identity, and never alters the caller's step.
    fn pop_preflight_stash(&mut self, recorded: bool, may_pop: bool) {
        let _ = recorded;
        let Some(identity) = self.preflight_stash.take() else {
            return;
        };
        let clean = git::preflight(&self.root).is_ok();
        let outcome = if may_pop && clean {
            match git::try_pop_stash(&self.root, &identity) {
                Ok(()) => DirtyHandling::StashedRestored,
                Err(_) => DirtyHandling::StashedLeft,
            }
        } else {
            DirtyHandling::StashedLeft
        };
        if outcome == DirtyHandling::StashedLeft {
            let _ = status::shared().stderr_log(
                "warning: the ejaj preflight stash was not restored and remains in the stash list. Find it with `git stash list` (look for `ejaj preflight stash`) and restore it when ready with `git stash pop`.",
            );
        }
        self.dirty_handling = Some(outcome);
    }

    /// The dirty handling this run records: continued when the episode was
    /// live at this run's start without a preflight stash, the pop outcome when
    /// a stash was created this run, and absent otherwise.
    fn derive_dirty_handling(&self) -> Option<DirtyHandling> {
        self.dirty_handling
    }

    /// Finalize one post-handoff run on a best-effort basis: collect usable
    /// trajectory usage, compose the run document and attempt exact-.ejaj
    /// persistence. Any collection or persistence failure is diagnostic only,
    /// so the original terminal Step is always returned unchanged.
    fn finalize_run(&mut self, dir: &Path, step: Step) -> Step {
        let started = self.run_started.unwrap_or_else(|| self.clock.now());
        let mut metrics = RunMetrics {
            schema_version: crate::metrics::METRICS_SCHEMA_VERSION,
            mode: self.config.mode_label().to_string(),
            terminal_outcome: Self::terminal_outcome_label(&step),
            terminal_detail: self.terminal_detail(&step),
            elapsed_ms: duration_ms(self.clock.now().saturating_sub(started)),
            plan_interview: PlanInterviewMetrics {
                turns: self.plan_turns,
                elapsed_ms: duration_ms(self.plan_elapsed),
            },
            spec_pass: self.spec_metrics.take(),
            tickets_pass: self.tickets_metrics.take(),
            triage: self.triage_metrics.take(),
            queue_rounds: std::mem::take(&mut self.queue_rounds),
            transition_gate: std::mem::take(&mut self.transition_gate_metrics),
            review_rounds: std::mem::take(&mut self.review_rounds),
            summary: self.summary_metrics.take(),
            dirty_handling: self.derive_dirty_handling(),
            ..RunMetrics::default()
        };
        self.dirty_handling = None;
        metrics.record_provider_models(&self.config);
        let base = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            self.root.join(dir)
        };
        match collect_trajectory_usage(&base.join("trajectories"), &self.config) {
            Ok(roles) => metrics.record_provider_roles(roles),
            Err(error) => {
                let _ = crate::status::shared().stderr_log(&format!(
                    "warning: could not collect run trajectory usage: {error}"
                ));
            }
        }
        if let Err(error) = persist_run_metrics(&self.root, dir, &metrics) {
            let _ = crate::status::shared()
                .stderr_log(&format!("warning: could not persist run metrics: {error}"));
        }
        self.run_started = None;
        self.plan_elapsed = Duration::ZERO;
        self.plan_turns = 0;
        step
    }

    /// The stable terminal outcome named by the run's primary Step.
    fn terminal_outcome_label(step: &Step) -> TerminalOutcome {
        match step {
            Step::Complete => TerminalOutcome::Complete,
            Step::Retry => TerminalOutcome::Retry,
            Step::WriteFailed { .. } => TerminalOutcome::WriteFailed,
            Step::SummaryFailed { .. } => TerminalOutcome::SummaryFailed,
            Step::GitFailed { .. } => TerminalOutcome::GitFailed,
            Step::NeedsDirtyChoice { .. } => TerminalOutcome::Retry,
        }
    }

    /// The phase or artifact that explains a non-complete terminal outcome.
    fn terminal_detail(&self, step: &Step) -> Option<String> {
        match step {
            Step::Complete => None,
            Step::Retry => self.run_terminal_detail.clone(),
            Step::WriteFailed { artifact, .. } => Some((*artifact).to_string()),
            Step::SummaryFailed { .. } => Some("summary".to_string()),
            Step::GitFailed { stage, .. } => Some((*stage).to_string()),
            Step::NeedsDirtyChoice { .. } => Some("dirty-choice".to_string()),
        }
    }

    /// Check the project root before a new REPL line starts. A session
    /// resuming after its own incomplete queue/review run only requires a
    /// readable Git repository; otherwise the status read must succeed and a
    /// clean tree proceeds. At a dirty encounter an explicit policy applies
    /// directly without asking, a live continued episode proceeds, and every
    /// other fresh session gets the recoverable dirty-choice step instead of a
    /// fatal failure.
    fn preflight_root(&mut self) -> Result<(), Step> {
        // Each run derives its own handling from this preflight and the pop
        // outcome at its exit; nothing from an earlier run or an earlier
        // askable step carries into it.
        self.dirty_handling = None;
        if self.dirty_from_retry {
            if self.dirty_episode {
                self.dirty_handling = Some(DirtyHandling::Continued);
            }
            return git::preflight_repository(&self.root).map_err(git_failure_step);
        }
        let changes = git::preflight_status(&self.root).map_err(git_failure_step)?;
        if changes.trim().is_empty() {
            self.dirty_episode = false;
            self.preexisting_paths.clear();
            self.dirty_handling = None;
            return Ok(());
        }
        if let Some(policy) = self.dirty_policy {
            self.apply_dirty_choice(policy, &changes)?;
            if self.dirty_episode && self.preflight_stash.is_none() {
                self.dirty_handling = Some(DirtyHandling::Continued);
            }
            return Ok(());
        }
        if self.dirty_episode {
            self.dirty_handling = Some(DirtyHandling::Continued);
            return Ok(());
        }
        Err(Step::NeedsDirtyChoice {
            summary: grouped_dirty_summary(&changes),
            changes,
            stash_available: git::has_initial_commit(&self.root),
        })
    }

    /// Ask the plan interview one turn and keep only a validated handoff.
    fn plan_handoff(&mut self, input: &str, dir: &Path) -> Result<Plan, Step> {
        let invocation = InvocationContext::new(&self.root, dir);
        let (outcome, elapsed) = {
            let clock = self.clock.as_ref();
            let plan_agent = &mut self.plan_agent;
            status::timed("plan-agent ask", || {
                measured_with(clock, || plan_agent.ask_in(input, invocation))
            })
        };
        self.plan_elapsed = self.plan_elapsed.saturating_add(elapsed);
        if !input.trim().is_empty() {
            self.plan_turns = self.plan_turns.saturating_add(1);
        }
        match outcome {
            plan::Outcome::Handoff(plan) => Ok(plan),
            // Nothing was handed off: no `finish_plan`, so no artifact and no
            // spec pass. Back at plan>> with no output. This is a plan
            // conversation retry, never a downstream handover: no agreed plan
            // exists to carry forward.
            plan::Outcome::TurnEnd => Err(Step::Retry),
            plan::Outcome::Failed(kind) => {
                let _ = status::shared().stderr_log(&format!(
                    "[WARN] Plan agent ended early ({}); still at plan>>.",
                    kind.label()
                ));
                Err(Step::Retry)
            }
        }
    }

    /// The cached specification to reuse for this invocation, if any.
    ///
    /// Reuse is eligible only on a clean retry whose typed plan is exactly the
    /// plan that produced the retained handoff. A dirty retry could have
    /// changed the tree the specification describes, and a different plan
    /// needs a fresh pass, so either case discards the single-entry cache
    /// before the caller runs the ordinary fresh pass. A fresh handoff replaces
    /// the pair only after its artifact is written.
    fn reusable_specification(&mut self, plan: &Plan) -> Option<Specification> {
        let eligible = !self.dirty_from_retry
            && self
                .specification_cache
                .as_ref()
                .is_some_and(|(cached_plan, _)| cached_plan == plan);
        if !eligible {
            self.specification_cache = None;
            return None;
        }
        self.specification_cache
            .as_ref()
            .map(|(_, specification)| specification.clone())
    }

    /// Run the one fresh specification pass and write its artifact.
    fn spec_pass(&mut self, plan: &Plan, dir: &Path) -> Result<Specification, Step> {
        if let Some(specification) = self.reusable_specification(plan) {
            // A reuse is not a spec pass: no model request, no metrics record
            // and no trajectory. It still writes this run's canonical artifact
            // through the same writer a fresh handoff uses.
            write_artifact(
                dir,
                "spec.md",
                &specification.to_markdown(),
                "spec",
                "spec written to",
            )?;
            return Ok(specification);
        }
        let invocation = InvocationContext::new(&self.root, dir);
        // Unattended, once, in its own transcript: the spec agent turns the plan
        // the user just confirmed into a self-contained technical specification.
        // No user turn happens in between.
        let _ = status::shared().stdout_markdown("\n=== Spec agent ===\n");
        let (attempt, elapsed) = {
            let clock = self.clock.as_ref();
            status::timed("spec pass", || {
                measured_with(clock, || {
                    attempt_with_fresh_session_retry(
                        "spec pass",
                        || spec::to_spec_in(&self.config, &self.scope, plan, invocation),
                        |outcome| match outcome {
                            spec::Outcome::Handoff(_) => None,
                            spec::Outcome::TurnEnd => Some(None),
                            spec::Outcome::Failed(kind) => Some(Some(*kind)),
                        },
                    )
                })
            })
        };
        let RetriedOutcome {
            outcome,
            retried,
            first_attempt_failure,
        } = attempt;
        self.spec_metrics = Some(PassMetrics {
            elapsed_ms: duration_ms(elapsed),
            outcome: match &outcome {
                spec::Outcome::Handoff(_) => PassOutcome::Handoff,
                spec::Outcome::TurnEnd => PassOutcome::TurnEnd,
                spec::Outcome::Failed(kind) => PassOutcome::from_failure_kind(*kind),
            },
            retried,
            retry_reason: first_attempt_failure,
            succeeded: matches!(&outcome, spec::Outcome::Handoff(_)),
        });
        match outcome {
            spec::Outcome::Handoff(specification) => {
                // The specification artifact is the object's rendering, on the
                // unchanged path. The object itself is kept: the tickets agent
                // renders it on its side of the boundary.
                write_artifact(
                    dir,
                    "spec.md",
                    &specification.to_markdown(),
                    "spec",
                    "spec written to",
                )?;
                // Only a fresh handoff whose artifact was written becomes the
                // reusable pair; a write failure cannot leave a specification
                // no run ever recorded.
                self.specification_cache = Some((plan.clone(), specification.clone()));
                Ok(specification)
            }
            // No specification was produced, so there is nothing to slice: the
            // tickets agent must not start on the plan alone. Back at plan>>
            // with no break.
            spec::Outcome::TurnEnd => {
                let _ = status::shared().stderr_log(
                    "[INFO] Spec agent ended its turn without handing over a specification; back \
                     at plan>>. Call `finish_plan` again with the revised plan.",
                );
                Err(self.downstream_retry(
                    plan,
                    "spec",
                    "ended its turn without handing over a specification",
                ))
            }
            spec::Outcome::Failed(kind) => {
                let _ = status::shared().stderr_log(&format!(
                    "[WARN] Spec agent ended early ({}); back at plan>>. Call `finish_plan` again \
                     with the revised plan.",
                    kind.label()
                ));
                Err(self.downstream_retry(plan, "spec", format!("ended early ({})", kind.label())))
            }
        }
    }

    /// Run the one fresh tickets pass over the specification.
    fn tickets_pass(
        &mut self,
        plan: &Plan,
        specification: &Specification,
        dir: &Path,
    ) -> Result<TicketSet, Step> {
        let invocation = InvocationContext::new(&self.root, dir);
        // Unattended, once, in its own transcript: the tickets agent turns the
        // specification into the ordered set the queue runs. There is no direct
        // specification-to-code path any more.
        let _ = status::shared().stdout_markdown("\n=== Tickets agent ===\n");
        let (attempt, elapsed) = {
            let clock = self.clock.as_ref();
            status::timed("tickets pass", || {
                measured_with(clock, || {
                    attempt_with_fresh_session_retry(
                        "tickets pass",
                        || {
                            tickets::to_tickets_in(
                                &self.config,
                                &self.scope,
                                specification,
                                invocation,
                            )
                        },
                        |outcome| match outcome {
                            tickets::Outcome::Handoff(_) => None,
                            tickets::Outcome::TurnEnd => Some(None),
                            tickets::Outcome::Failed(kind) => Some(Some(*kind)),
                        },
                    )
                })
            })
        };
        let RetriedOutcome {
            outcome,
            retried,
            first_attempt_failure,
        } = attempt;
        self.tickets_metrics = Some(PassMetrics {
            elapsed_ms: duration_ms(elapsed),
            outcome: match &outcome {
                tickets::Outcome::Handoff(_) => PassOutcome::Handoff,
                tickets::Outcome::TurnEnd => PassOutcome::TurnEnd,
                tickets::Outcome::Failed(kind) => PassOutcome::from_failure_kind(*kind),
            },
            retried,
            retry_reason: first_attempt_failure,
            succeeded: matches!(&outcome, tickets::Outcome::Handoff(_)),
        });
        match outcome {
            tickets::Outcome::Handoff(set) => Ok(set),
            tickets::Outcome::TurnEnd => {
                let _ = status::shared().stderr_log(
                    "[INFO] Tickets agent ended its turn without handing over a ticket set; back \
                     at plan>>. There is no direct specification-to-code path: call \
                     `finish_plan` again so the tickets agent can call `finish_tickets`.",
                );
                Err(self.downstream_retry(
                    plan,
                    "tickets",
                    "ended its turn without handing over a ticket set",
                ))
            }
            tickets::Outcome::Failed(kind) => {
                let _ = status::shared().stderr_log(&format!(
                    "[WARN] Tickets agent ended early ({}); back at plan>>. There is no direct \
                     specification-to-code path: call `finish_plan` again so the tickets agent \
                     can call `finish_tickets`.",
                    kind.label()
                ));
                Err(self.downstream_retry(
                    plan,
                    "tickets",
                    format!("ended early ({})", kind.label()),
                ))
            }
        }
    }

    /// Run one fresh read-only triage pass, write its validated report and
    /// return it. The caller decides whether the report authorizes the queue,
    /// starts the one eligible repair, or takes the existing blocked-report
    /// retry; this pass itself never repairs or queues.
    fn triage_pass(
        &mut self,
        plan: &Plan,
        specification: &Specification,
        set: &TicketSet,
        dir: &Path,
    ) -> Result<TriageReport, Step> {
        let invocation = InvocationContext::new(&self.root, dir);
        // Unattended, once, in its own transcript: the triage agent audits the
        // original draft set -- the specification it was sliced from and every
        // draft ticket, unchanged -- before the queue is constructed or run. The
        // pass is offered no `bash` and its scripts run read-only.
        let _ = status::shared().stdout_markdown("\n=== Triage agent ===\n");
        let (attempt, elapsed) = {
            let clock = self.clock.as_ref();
            status::timed("triage pass", || {
                measured_with(clock, || {
                    attempt_with_fresh_session_retry(
                        "triage pass",
                        || {
                            triage::audit_in(
                                &self.config,
                                &self.scope,
                                specification,
                                set,
                                invocation,
                            )
                        },
                        |outcome| match outcome {
                            triage::Outcome::Handoff(_) => None,
                            triage::Outcome::TurnEnd => Some(None),
                            triage::Outcome::Failed(kind) => Some(Some(*kind)),
                        },
                    )
                })
            })
        };
        let RetriedOutcome {
            outcome,
            retried,
            first_attempt_failure,
        } = attempt;
        // The pass record is filled before any artifact write, so a failed
        // write still leaves the reached pass measured and its handoff known.
        let pass = PassMetrics {
            elapsed_ms: duration_ms(elapsed),
            outcome: match &outcome {
                triage::Outcome::Handoff(_) => PassOutcome::Handoff,
                triage::Outcome::TurnEnd => PassOutcome::TurnEnd,
                triage::Outcome::Failed(kind) => PassOutcome::from_failure_kind(*kind),
            },
            retried,
            retry_reason: first_attempt_failure,
            succeeded: matches!(&outcome, triage::Outcome::Handoff(_)),
        };
        let report = match outcome {
            triage::Outcome::Handoff(report) => {
                // The validated typed report is the sole authority on whether
                // the queue runs: one classification per draft ticket, every one
                // ready-for-agent. Anything else -- a ticket needing a human
                // answer, or a `wontfix` -- blocks the whole set. No subset
                // runs, and nothing waits for an interactive answer.
                let authorized = authorizes_queue(&report);
                self.triage_metrics = Some(triage_metrics(pass, &report, authorized));

                // The artifact is the typed report's own rendering, in
                // draft-ticket order, written beside `plan.md` and `spec.md`
                // for every valid report -- ready or blocked. A write that
                // fails is reported before anything is queued, so no ticket can
                // run without its audit on record.
                write_artifact(
                    dir,
                    TRIAGE_ARTIFACT,
                    &report.to_markdown(set),
                    "triage",
                    "triage report written to",
                )?;

                report
            }
            // No report exists, so the draft set was not audited and the queue
            // must not run: back at plan>> with no break and no execution.
            triage::Outcome::TurnEnd => {
                self.triage_metrics = Some(TriageMetrics {
                    pass,
                    ..TriageMetrics::default()
                });
                let _ = status::shared().stderr_log(
                    "[INFO] Triage agent ended its turn without handing over a triage report; the draft set was not audited, so no ticket ran. The run is incomplete and retryable: back at plan>>. Call `finish_plan` again to start a new run.",
                );
                return Err(self.downstream_retry(
                    plan,
                    "triage",
                    "ended its turn without handing over a triage report; the draft set was not audited",
                ));
            }
            triage::Outcome::Failed(kind) => {
                self.triage_metrics = Some(TriageMetrics {
                    pass,
                    ..TriageMetrics::default()
                });
                let _ = status::shared().stderr_log(&format!(
                    "[WARN] Triage agent ended early ({}); the draft set was not audited, so no ticket ran. The run is incomplete and retryable: back at plan>>. Call `finish_plan` again to start a new run.",
                    kind.label()
                ));
                return Err(self.downstream_retry(
                    plan,
                    "triage",
                    format!(
                        "ended early ({}); the draft set was not audited",
                        kind.label()
                    ),
                ));
            }
        };

        Ok(report)
    }

    /// Take the existing blocked-report retry: log the valid report's findings
    /// and return to the plan REPL with the blocker detail. The report on disk
    /// stays the authority; no ticket runs.
    fn contains_needs_info(report: &TriageReport) -> bool {
        report
            .tickets
            .iter()
            .any(|c| c.state == TriageState::NeedsInfo)
    }

    fn run_triage_clarification(&mut self, pending: TriageClarification, dir: &Path) -> Step {
        let kickoff = crate::prompts::clarification_kickoff(&pending.report, &pending.set);
        let _ = status::shared().stdout_markdown("\n=== Plan agent ===\n");
        let clarification_started = self.clock.now();
        let (outcome, elapsed) = measured_with(&*self.clock, || {
            self.plan_agent
                .ask_clarification_in(&kickoff, InvocationContext::new(&self.root, dir))
        });
        match outcome {
            plan::ClarificationOutcome::Asked => {
                self.run_started = Some(clarification_started);
                self.plan_elapsed = elapsed;
                Step::Retry
            }
            plan::ClarificationOutcome::Unanswered => {
                let _ = status::shared().stderr_log(
                    "[WARN] The clarification turn ended: no clarifying question was produced.",
                );
                self.plan_agent.record_downstream_retry(
                    &pending.plan,
                    "triage",
                    &triage_blockers(&pending.report),
                );
                Step::Retry
            }
            plan::ClarificationOutcome::Failed(kind) => {
                let _ = status::shared().stderr_log(&format!(
                    "[WARN] The clarification turn failed ({}).",
                    kind.label()
                ));
                self.plan_agent.record_downstream_retry(
                    &pending.plan,
                    "triage",
                    &triage_blockers(&pending.report),
                );
                Step::Retry
            }
        }
    }

    fn blocked_triage_retry(
        &mut self,
        plan: &Plan,
        report: &TriageReport,
        set: &TicketSet,
    ) -> Step {
        if Self::contains_needs_info(report) {
            let blocked = report.to_blocked_markdown(set);
            let _ =
                status::shared().stdout_markdown(blocked.strip_suffix('\n').unwrap_or(&blocked));
            let _ = status::shared().stderr_log("[WARN] Triage stopped on needs-info, so no subset of the draft set executed. Returning to the Plan agent to gather user input before the next run.");
            let step = self.downstream_retry(plan, "triage", triage_blockers(report));
            self.pending_clarification = Some(TriageClarification {
                plan: plan.clone(),
                report: report.clone(),
                set: set.clone(),
            });
            return step;
        }
        let markdown = report.to_markdown(set);
        let _ = status::shared().stdout_markdown(markdown.strip_suffix('\n').unwrap_or(&markdown));
        let _ = status::shared().stderr_log(
            "[WARN] Triage did not mark every draft ticket ready-for-agent, so no ticket ran; the findings above say what blocks each one. The run is incomplete and retryable: no subset of the draft set executes, and no answer is waited for. Deal with the blockers and call `finish_plan` again to start a new run.",
        );
        self.downstream_retry(plan, "triage", triage_blockers(report))
    }

    /// Run the one eligible repair and its one follow-up audit. The repair is
    /// invoked exactly once with the unchanged specification, the original set
    /// and the initial report. A valid handoff replaces the Markdown ticket
    /// artifacts with the complete repaired set before one fresh audit of that
    /// set runs; only an authorizing follow-up report reaches the queue.
    fn repair_and_audit(
        &mut self,
        plan: &Plan,
        specification: &Specification,
        prior: TicketSet,
        initial_report: &TriageReport,
        tickets_dir: &Path,
        dir: &Path,
    ) -> Result<(TicketSet, TriageReport), Step> {
        self.record_repair_metrics(true, false);
        let repaired = self.repair_pass(plan, specification, &prior, initial_report, dir)?;
        // The replacement comes before the follow-up audit: the audit reads the
        // typed repaired set, and the artifacts must already describe exactly
        // that set so no stale Markdown file survives a removed or renamed id.
        replace_tickets(tickets_dir, &repaired.tickets)?;
        let report = match self.triage_pass(plan, specification, &repaired, dir) {
            Ok(report) => report,
            Err(step) => {
                self.record_repair_metrics(true, false);
                return Err(step);
            }
        };
        if !authorizes_queue(&report) {
            self.record_repair_metrics(true, false);
            return Err(self.blocked_triage_retry(plan, &report, &repaired));
        }
        self.record_repair_metrics(true, true);
        Ok((repaired, report))
    }

    /// Invoke the tickets-phase repair producer exactly once. The pass keeps the
    /// same provider route the tickets phase already uses, and a missing or
    /// failed handoff returns to the plan REPL without a second repair attempt.
    fn repair_pass(
        &mut self,
        plan: &Plan,
        specification: &Specification,
        prior: &TicketSet,
        triage_report: &TriageReport,
        dir: &Path,
    ) -> Result<TicketSet, Step> {
        let invocation = InvocationContext::new(&self.root, dir);
        let _ = status::shared().stdout_markdown("\n=== Tickets repair agent ===\n");
        match tickets::repair_tickets_in(
            &self.config,
            &self.scope,
            specification,
            prior,
            triage_report,
            invocation,
        ) {
            tickets::Outcome::Handoff(repaired) => Ok(repaired),
            tickets::Outcome::TurnEnd => {
                let _ = status::shared().stderr_log(
                    "[INFO] Tickets repair agent ended its turn without handing over a repaired set; no repaired ticket ran. The run is incomplete and retryable: back at plan>>. Call `finish_plan` again to start a new run.",
                );
                // A failed handoff produced no replacement set: the initial
                // report remains the authority and its blockers are the retry
                // guidance, exactly as they were before the repair attempt.
                Err(self.blocked_triage_retry(plan, triage_report, prior))
            }
            tickets::Outcome::Failed(kind) => {
                let _ = status::shared().stderr_log(&format!(
                    "[WARN] Tickets repair agent ended early ({}); no repaired ticket ran. The run is incomplete and retryable: back at plan>>. Call `finish_plan` again to start a new run.",
                    kind.label()
                ));
                Err(self.blocked_triage_retry(plan, triage_report, prior))
            }
        }
    }

    /// Record whether the one repair was attempted and whether its follow-up
    /// audit authorized the queue.
    fn record_repair_metrics(&mut self, attempted: bool, succeeded: bool) {
        let metrics = self
            .triage_metrics
            .get_or_insert_with(TriageMetrics::default);
        metrics.repair_attempted = Some(attempted);
        metrics.repair_succeeded = Some(succeeded);
    }

    /// Drive the bounded queue-and-review loop to its termination, keeping the
    /// content and review state the summary pass is handed.
    /// Retain every completed queue round, transition-gate invocation, and
    /// review pass for the finalizer even when the loop exits with a write
    /// failure after the measurement was already taken.
    fn retain_progress(&mut self, progress: &ReviewProgress) {
        self.queue_rounds = progress.queue_rounds.clone();
        self.review_rounds = progress.review_rounds.clone();
        self.transition_gate_metrics = TransitionGateMetrics {
            runs: progress.transition_gate_runs,
            failures: progress.transition_gate_failures,
            elapsed_ms: progress.transition_gate_elapsed_ms,
        };
    }

    fn queue_and_review(
        &mut self,
        specification: &Specification,
        set: TicketSet,
        triage: &TriageReport,
        tickets_dir: &Path,
        dir: &Path,
    ) -> Result<RunReview, Step> {
        let status_path = tickets_dir.join("queue-status.json");
        // The report sits beside the plan and the specification: the `tickets`
        // directory holds one markdown file per ticket id and nothing else.
        let report_path = dir.join("queue-report.md");
        let mut progress = ReviewProgress::new(set, triage);
        let result = (|| -> Result<RunReview, Step> {
            loop {
                progress.queue_round += 1;
                let result = if progress.current_set.tickets.is_empty() {
                    self.record_precompleted_round(&progress, &status_path, &report_path)
                } else {
                    self.run_queue_round(&progress, dir, &status_path, &report_path)
                };

                progress.queue_rounds.push(QueueRoundRecord::new(
                    u64::try_from(progress.queue_round).unwrap_or(u64::MAX),
                    queue_round_outcome(&result.outcome),
                    result.metrics.clone(),
                ));

                match &result.outcome {
                    orchestrator::Outcome::Resolved => {}
                    orchestrator::Outcome::Incomplete => {
                        let _ = status::shared().stderr_log(
                        "[WARN] the run did not resolve every ticket; the plan tool must be called \
                         again to start a new run.",
                    );
                        return Ok(RunReview::terminated(
                            RunTermination::Queue(orchestrator::Outcome::Incomplete),
                            result.report,
                            &progress,
                        ));
                    }
                    orchestrator::Outcome::Stopped { ticket, reason } => {
                        let _ = status::shared().stderr_log(&format!(
                        "[WARN] Queue stopped on ticket `{}`: {}; the queue stopped and the plan \
                         tool must be called again to start a new run.",
                        ticket, reason
                    ));
                        return Ok(RunReview::terminated(
                            RunTermination::Queue(orchestrator::Outcome::Stopped {
                                ticket: ticket.clone(),
                                reason: reason.clone(),
                            }),
                            result.report,
                            &progress,
                        ));
                    }
                }

                progress
                    .prior_completed
                    .extend(progress.current_set.tickets.iter().cloned());

                match self.transition_gate(&mut progress, tickets_dir)? {
                    TransitionGate::Passed => {}
                    TransitionGate::Queued => continue,
                    TransitionGate::Terminated(termination) => {
                        return Ok(RunReview::terminated(termination, result.report, &progress));
                    }
                }

                progress.review_round += 1;
                match self.review_round(
                    &mut progress,
                    specification,
                    &result.report,
                    dir,
                    tickets_dir,
                )? {
                    ReviewRound::Queued => {}
                    ReviewRound::Passed => {
                        return Ok(RunReview::terminated(
                            RunTermination::Queue(orchestrator::Outcome::Resolved),
                            result.report,
                            &progress,
                        ));
                    }
                    ReviewRound::Terminated(termination) => {
                        return Ok(RunReview::terminated(termination, result.report, &progress));
                    }
                }
            }
        })();
        self.retain_progress(&progress);
        result
    }

    /// Record an initial set whose every draft ticket was triaged done: no
    /// ticket, gate or code-agent request runs, but the cumulative status and
    /// report are still generated for the review and summary phases.
    fn record_precompleted_round(
        &self,
        progress: &ReviewProgress,
        status_path: &Path,
        report_path: &Path,
    ) -> orchestrator::QueueResult {
        let _ = status::shared().stdout_markdown("\n=== Ticket queue ===\n");
        orchestrator::record_precompleted(&progress.prior_completed, status_path, report_path)
    }

    /// Invoke one queue round and report its total and residual elapsed lines.
    fn run_queue_round(
        &self,
        progress: &ReviewProgress,
        dir: &Path,
        status_path: &Path,
        report_path: &Path,
    ) -> orchestrator::QueueResult {
        let _ = status::shared().stdout_markdown("\n=== Ticket queue ===\n");
        // The whole invocation is one interval: the ticket attempts, their
        // verification gates, every persistence write and the report are all
        // inside the call this measures, and none of them is timed apart. A
        // fresh accumulator is created for this one invocation and discarded
        // after return, so no earlier round can contribute to this round's
        // residual.
        let mut contributions = crate::timing::QueueContributions::new();
        let (result, elapsed) = crate::timing::measured(|| {
            orchestrator::run_with_prior_contributions_in_session(
                &self.config,
                &self.scope,
                &self.root,
                Some(dir),
                progress.triage.as_ref(),
                &progress.prior_completed,
                &progress.current_set,
                orchestrator::QueueInvocation {
                    status_path,
                    report_path,
                    contributions: &mut contributions,
                },
            )
        });
        // Report the existing total first, then the residual: the part of that
        // same measured interval not already attributed to a model attempt, an
        // executed command or a verification gate. The attribution travels back
        // with the result so the round's metrics carry exactly the numbers the
        // lines report.
        finish_timed_queue_round(
            &mut *status::shared(),
            progress.queue_round,
            &contributions,
            elapsed,
            result,
        )
    }

    /// Run the repository-wide full test suite gate after a resolved queue
    /// round and before the review agent is called, when the project root
    /// declares a standard test manifest (`Cargo.toml` or `package.json`).
    fn transition_gate(
        &self,
        progress: &mut ReviewProgress,
        tickets_dir: &Path,
    ) -> Result<TransitionGate, Step> {
        let Some(command) = transition_gate_command(&self.root) else {
            progress.transition_failures = 0;
            return Ok(TransitionGate::Passed);
        };

        let _ =
            status::shared().stdout_markdown(&format!("\n=== Transition gate ({command}) ===\n"));
        // The measured interval encloses the command invocation alone: the
        // header above and every result line below stay outside it, and nothing
        // is reported -- the gate adds accounting, never output. A missing
        // manifest returned above, so only an actual invocation is counted.
        let (result, elapsed) =
            crate::timing::measured(|| crate::tools::run_command_in(&self.root, command));
        progress.transition_gate_runs = progress.transition_gate_runs.saturating_add(1);
        progress.transition_gate_elapsed_ms = progress
            .transition_gate_elapsed_ms
            .saturating_add(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
        // Both totals are recorded before the result is handled, so a passing
        // attempt, a queued repair attempt and a terminating attempt all retain
        // the invocation that produced them.
        match result {
            Ok(_) => {
                progress.transition_failures = 0;
                let _ = status::shared()
                    .stdout_log(&format!("[INFO] transition gate `{command}` passed"));
                Ok(TransitionGate::Passed)
            }
            Err(output) => {
                // Every actual invocation that returns an error contributes
                // exactly one cumulative failure, whether it queues a repair or
                // terminates the run. The consecutive-failure counter below is
                // handled separately and still resets on a pass.
                progress.transition_gate_failures =
                    progress.transition_gate_failures.saturating_add(1);
                self.handle_transition_gate_failure(progress, tickets_dir, command, &output)
            }
        }
    }

    /// Queue a synthetic repair ticket for a failed transition gate, or stop
    /// when the consecutive failure bound or fix-round cap is reached.
    fn handle_transition_gate_failure(
        &self,
        progress: &mut ReviewProgress,
        tickets_dir: &Path,
        command: &str,
        output: &str,
    ) -> Result<TransitionGate, Step> {
        progress.transition_failures += 1;
        let reason = transition_failure_excerpt(output);
        if progress.transition_failures >= MAX_STALLED_REVIEW_ROUNDS
            || progress.queue_round > MAX_FIX_QUEUE_ROUNDS
        {
            let _ = status::shared().stderr_log(&format!(
                "[WARN] transition gate `{command}` failed after queue round {} ({reason}); \
                 the plan tool must be called again to start a new run.",
                progress.queue_round
            ));
            return Ok(TransitionGate::Terminated(
                RunTermination::TransitionGateFailed {
                    round: progress.queue_round,
                    command: command.to_string(),
                    reason,
                },
            ));
        }

        let _ = status::shared().stderr_log(&format!(
            "[WARN] transition gate `{command}` failed after queue round {}; \
             queueing a repair ticket before review.",
            progress.queue_round
        ));
        let ticket = transition_fix_ticket(progress.queue_round, command, &reason);
        write_tickets(tickets_dir, std::slice::from_ref(&ticket))?;
        progress.all_tickets.push(ticket.clone());
        progress.current_set = TicketSet {
            tickets: vec![ticket],
        };
        Ok(TransitionGate::Queued)
    }

    /// Run one review round, write its cumulative artifact and either queue its
    /// fixes or report how the loop ended.
    fn review_round(
        &mut self,
        progress: &mut ReviewProgress,
        specification: &Specification,
        queue_report: &str,
        dir: &Path,
        tickets_dir: &Path,
    ) -> Result<ReviewRound, Step> {
        let invocation = InvocationContext::new(&self.root, dir);
        let _ = status::shared().stdout_markdown("\n=== Review agent ===\n");
        let existing_ids: Vec<String> = progress
            .all_tickets
            .iter()
            .map(|ticket| ticket.id.trim().to_string())
            .collect();
        // The round number is the loop's own one-based review state: the
        // original queue's review is round one, and every review-generated fix
        // queue adds exactly one more.
        let round = progress.review_round;
        let label = format!("review round {round}");
        let (attempt, elapsed) = status::timed(&label, || {
            let clock = self.clock.as_ref();
            measured_with(clock, || {
                attempt_with_fresh_session_retry(
                    &label,
                    || {
                        review::audit_in(
                            &self.config,
                            review::ReviewInputs {
                                scope: &self.scope,
                                specification,
                                tickets: &progress.all_tickets,
                                report: queue_report,
                                prior_reviews: &progress.reviews,
                                existing_ticket_ids: &existing_ids,
                            },
                            invocation,
                        )
                    },
                    |outcome| match outcome {
                        review::Outcome::Handoff(_) => None,
                        review::Outcome::TurnEnd => Some(None),
                        review::Outcome::Failed(kind) => Some(Some(*kind)),
                    },
                )
            })
        });
        let elapsed_ms = duration_ms(elapsed);
        let round_num = u64::try_from(round).unwrap_or(u64::MAX);
        let review_report = match attempt.outcome {
            review::Outcome::Handoff(report) => report,
            review::Outcome::TurnEnd => {
                progress.review_rounds.push(ReviewRoundMetrics {
                    round: round_num,
                    elapsed_ms,
                    outcome: ReviewRoundOutcome::TurnEnd,
                    retried: attempt.retried,
                    retry_reason: attempt.first_attempt_failure,
                    succeeded: false,
                    findings: None,
                    fixes: None,
                });
                let _ = status::shared().stderr_log(
                    "[WARN] Review agent ended its turn without handing over a review report; \
                     back at plan>>. Call `finish_plan` again to start a new run.",
                );
                return Ok(ReviewRound::Terminated(RunTermination::ReviewIncomplete {
                    reason: "the review agent ended its turn without calling `finish_review`"
                        .to_string(),
                }));
            }
            review::Outcome::Failed(kind) => {
                progress.review_rounds.push(ReviewRoundMetrics {
                    round: round_num,
                    elapsed_ms,
                    outcome: ReviewRoundOutcome::Failed,
                    retried: attempt.retried,
                    retry_reason: attempt.first_attempt_failure,
                    succeeded: false,
                    findings: None,
                    fixes: None,
                });
                let _ = status::shared().stderr_log(&format!(
                    "[WARN] Review agent ended early ({}); back at plan>>. Call `finish_plan` \
                     again to start a new run.",
                    kind.label()
                ));
                return Ok(ReviewRound::Terminated(RunTermination::ReviewIncomplete {
                    reason: format!("the review agent ended early ({})", kind.label()),
                }));
            }
        };

        progress.reviews.push(review_report.clone());
        let findings_count = u64::try_from(review_report.findings.len()).unwrap_or(u64::MAX);
        let fix_count = u64::try_from(review_report.fixes.len()).unwrap_or(u64::MAX);
        progress.review_rounds.push(ReviewRoundMetrics {
            round: round_num,
            elapsed_ms,
            outcome: if fix_count == 0 {
                ReviewRoundOutcome::Passed
            } else {
                ReviewRoundOutcome::FixesQueued
            },
            retried: attempt.retried,
            retry_reason: attempt.first_attempt_failure,
            succeeded: true,
            findings: Some(findings_count),
            fixes: Some(fix_count),
        });
        progress.review_markdown = render_reviews(&progress.reviews);
        write_artifact(
            dir,
            "review.md",
            &progress.review_markdown,
            "review",
            "review written to",
        )?;

        if review_report.fixes.is_empty() {
            let _ = status::shared().stdout_log(&format!("[INFO] review round {round} passed"));
            return Ok(ReviewRound::Passed);
        }

        let prior_reviews = &progress.reviews[..progress.reviews.len() - 1];
        if let Some(reason) = review_circuit_breaker(prior_reviews, &review_report) {
            if let Some(record) = progress.review_rounds.last_mut() {
                record.outcome = ReviewRoundOutcome::CircuitBroken;
            }
            let _ = status::shared().stderr_log(&format!(
                "[WARN] review circuit breaker tripped on round {round} ({reason}); \
                 the plan tool must be called again to start a new run."
            ));
            return Ok(ReviewRound::Terminated(
                RunTermination::ReviewCircuitBroken { round, reason },
            ));
        }

        // The last permitted review still reported fixes: every permitted
        // review-generated fix queue has run, and the final review's fix set
        // is deliberately not queued. The run stays incomplete and retryable,
        // exactly as any other non-passing review does.
        if round >= MAX_REVIEW_ROUNDS {
            if let Some(record) = progress.review_rounds.last_mut() {
                record.outcome = ReviewRoundOutcome::RoundCapReached;
            }
            let _ = status::shared().stderr_log(&format!(
                "[WARN] review still reported {} finding(s) after {MAX_REVIEW_ROUNDS} review \
                 rounds; the plan tool must be called again to start a new run.",
                review_report.findings.len()
            ));
            return Ok(ReviewRound::Terminated(RunTermination::ReviewCapReached {
                rounds: round,
                findings: review_report.findings.len(),
            }));
        }

        write_tickets(tickets_dir, &review_report.fixes)?;
        progress
            .all_tickets
            .extend(review_report.fixes.iter().cloned());
        progress.current_set = TicketSet {
            tickets: review_report.fixes,
        };
        Ok(ReviewRound::Queued)
    }

    /// Run the one summary pass over this invocation's own report and reviews.
    fn summary_pass(&mut self, run: &RunReview, dir: &Path) -> Result<String, Step> {
        let invocation = InvocationContext::new(&self.root, dir);
        let attempt = status::timed("summary pass", || {
            summary::summarize_with_metrics_in(
                &self.config,
                summary::SummaryRequest {
                    scope: &self.scope,
                    outcome: &termination_outcome(&run.termination),
                    report: &run.report,
                    review: &run.review_markdown,
                    ticket_ids: &run.generated_ids,
                    preexisting_paths: &self.preexisting_paths,
                },
                invocation,
            )
        });
        self.summary_metrics = Some(attempt.metrics);
        match attempt.outcome {
            summary::Outcome::Summary(text) => Ok(text),
            summary::Outcome::Invalid(reason) => Err(Step::SummaryFailed { reason }),
            summary::Outcome::Failed(kind) => Err(Step::SummaryFailed {
                reason: format!("the summary agent ended early ({})", kind.label()),
            }),
        }
    }

    /// Record a resolved queue that passed its review. Any other termination
    /// keeps its summary artifact and runs no Git operation at all.
    fn record_run(&self, run: &RunReview, dir: &Path, text: &str) -> Result<(), Step> {
        if !matches!(
            &run.termination,
            RunTermination::Queue(orchestrator::Outcome::Resolved)
        ) {
            return Ok(());
        }
        let Err(failure) = git::finalize(&self.root, text) else {
            return Ok(());
        };

        // The default-branch recording saves every visible change -- this run's
        // summary artifact among them -- in a stash before it switches, pulls,
        // creates the summary branch and reapplies that stash. A fatal operation
        // in between leaves the artifact only in the retained stash, and a
        // tracked artifact can be restored to its committed bytes by the stash
        // itself. Every finalize failure therefore rewrites the canonical text
        // to the path the run used, whether or not that path is still present; a
        // path that is still there with stale restored bytes is overwritten too.
        // The Git failure is still the result: this is not a rollback, touches no
        // Git state, and no later Git operation runs. A recovery write that
        // fails is ignored, so the original stage and reason survive.
        let _ = write_handoff(dir, "change-summary.md", text);
        Err(Step::GitFailed {
            stage: failure.stage,
            reason: failure.reason,
        })
    }

    /// Emit the summary after any required Git recording, then report the
    /// caller-visible step for the run's termination.
    fn finish(&mut self, run: RunReview, plan: &Plan, text: &str) -> Step {
        let _ = emit_summary(&mut status::shared(), text);

        // A completed run ends the cached handoff's lifetime: a later ask on
        // this same pipeline must start a fresh specification pass for its own
        // plan rather than reuse the specification the completed run used.
        if matches!(
            &run.termination,
            RunTermination::Queue(orchestrator::Outcome::Resolved)
        ) {
            self.dirty_from_retry = false;
            self.dirty_episode = false;
            self.preexisting_paths.clear();
            self.specification_cache = None;
            return Step::Complete;
        }

        // A downstream retry is dirty only when the run left uncommitted
        // working-tree changes: those changes are what the cached
        // specification no longer describes. A retry that left the tree clean
        // keeps the retained pair -- and clean-retry eligibility, so the next
        // ask still requires the stricter clean-tree preflight -- whereas a
        // dirty retry discards the pair and only requires a readable
        // repository for the next ask.
        if git::preflight(&self.root).is_ok() {
            self.dirty_from_retry = false;
            self.dirty_episode = false;
            self.preexisting_paths.clear();
        } else {
            self.dirty_from_retry = true;
            self.specification_cache = None;
        }
        let (phase, detail) = retry_termination_detail(&run.termination, &run.report);
        self.downstream_retry(plan, phase, detail)
    }

    /// Record one concise downstream phase outcome in the plan agent's
    /// assistant handover and return the recoverable step.
    ///
    /// Every downstream retry path goes through here after a validated plan
    /// handoff, so the next plan request resumes from the agreed plan plus what
    /// sent the run back. A plan-conversation retry before the handoff, a fatal
    /// Git, artifact-write or summary failure never takes this path.
    fn downstream_retry(
        &mut self,
        plan: &Plan,
        phase: &'static str,
        detail: impl AsRef<str>,
    ) -> Step {
        self.plan_agent
            .record_downstream_retry(plan, phase, detail.as_ref());
        self.run_terminal_detail = Some(phase.to_string());
        Step::Retry
    }
}

/// One concise triage outcome naming every non-ready draft ticket and its
/// blocker. The plan handover keeps the first part of the blocker when the
/// explanation is long, so the reason the run returned is never lost entirely.
fn triage_blockers(report: &TriageReport) -> String {
    let blockers: Vec<String> = report
        .tickets
        .iter()
        .filter(|classification| !classification.state.authorizes_queue())
        .map(|classification| {
            let explanation = classification
                .blocker_explanation
                .as_deref()
                .unwrap_or("no blocker explanation");
            format!(
                "{} ({}): {}",
                classification.ticket_id.trim(),
                classification.state.wire(),
                explanation
            )
        })
        .collect();

    if blockers.is_empty() {
        "the report did not mark every draft ticket ready-for-agent".to_string()
    } else {
        blockers.join("; ")
    }
}

/// Partition one valid triage report into the counts a pass record carries:
/// ready-for-agent, done, and every other (blocked) state. Draft is the report's
/// one-classification-per-draft length, and the authorization is the same
/// predicate the queue decision reads, recorded exactly as answered.
fn triage_metrics(
    pass: PassMetrics,
    report: &TriageReport,
    authorized_queue: bool,
) -> TriageMetrics {
    let mut ready = 0u64;
    let mut done = 0u64;
    let mut blocked = 0u64;
    for classification in &report.tickets {
        match classification.state {
            TriageState::ReadyForAgent => ready = ready.saturating_add(1),
            TriageState::Done => done = done.saturating_add(1),
            _ => blocked = blocked.saturating_add(1),
        }
    }
    TriageMetrics {
        pass,
        draft_count: Some(u64::try_from(report.tickets.len()).unwrap_or(u64::MAX)),
        ready_count: Some(ready),
        done_count: Some(done),
        blocked_count: Some(blocked),
        queue_authorized: Some(authorized_queue),
        ..TriageMetrics::default()
    }
}

/// One concise queue outcome for the plan handover. The report's own failed
/// ticket sections supply the relevant gate/agent result, so a drained queue
/// names what actually went wrong instead of only restating its status.
fn queue_retry_detail(outcome: &orchestrator::Outcome, report: &str) -> String {
    match outcome {
        orchestrator::Outcome::Resolved => "completed every ticket".to_string(),
        orchestrator::Outcome::Incomplete => {
            let failures = queue_failures(report);
            if failures.is_empty() {
                "drained without completing every ticket".to_string()
            } else {
                format!("drained without completing every ticket ({failures})")
            }
        }
        orchestrator::Outcome::Stopped { ticket, reason } => {
            let ticket = ticket.trim();
            if ticket.is_empty() {
                format!("stopped before any ticket started: {reason}")
            } else {
                format!("stopped on ticket `{ticket}`: {reason}")
            }
        }
    }
}

/// The failed ticket sections of a queue report, as "id: ending" fragments in
/// emitted order. A failed section's valid fenced gate diagnostic is appended
/// to its fragment; an absent or malformed diagnostic leaves the id and ending
/// untouched, and a non-failed section never contributes one.
fn queue_failures(report: &str) -> String {
    let lines: Vec<&str> = report.lines().collect();
    let mut failures = Vec::new();
    let mut id: Option<String> = None;
    let mut status: Option<String> = None;
    let mut ended: Option<String> = None;
    let mut gate: Option<String> = None;
    let mut index = 0usize;

    while index < lines.len() {
        let line = lines[index];
        if let Some(section) = line.strip_prefix("## ") {
            flush_queue_failure(&mut failures, &mut id, &mut status, &mut ended, &mut gate);
            id = Some(section.trim().to_string());
            status = None;
            ended = None;
            gate = None;
        } else if let Some(value) = line.strip_prefix("- Status: ") {
            status = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("- Ended: ") {
            ended = Some(value.trim().to_string());
        } else if line == "- Gate output:" {
            let (output, next) = parse_gate_output(&lines, index + 1);
            gate = output;
            index = next;
            continue;
        }
        index += 1;
    }
    flush_queue_failure(&mut failures, &mut id, &mut status, &mut ended, &mut gate);
    failures.join("; ")
}

/// The number of backticks when `line` is a standalone Markdown fence, or
/// `None` when it is not.
fn fence_ticks(line: &str) -> Option<usize> {
    let trimmed = line.trim();
    if trimmed.len() >= 3 && trimmed.chars().all(|ch| ch == '`') {
        Some(trimmed.len())
    } else {
        None
    }
}

/// Parse one fenced gate diagnostic beginning after `- Gate output:`.
///
/// The opener must be a standalone backtick fence. Content is every line up to
/// a closing fence at least as long as the opener, so arbitrary multiline gate
/// text -- including heading-like lines followed by report-field-like lines --
/// stays inside the excerpt. A candidate ticket-section header only ends the
/// block when the fence never closes: a fence-sized line that belongs to the
/// next ticket's open block is not a closing fence, and the parser resumes at
/// the first section-like line instead of inventing an excerpt. A missing
/// closing fence or blank content is malformed and yields no diagnostic. The
/// returned index is the line after the block when it is well formed, or the
/// input position when no valid opener follows, so the surrounding section
/// parser keeps reading.
fn parse_gate_output(lines: &[&str], start: usize) -> (Option<String>, usize) {
    let Some(opener) = lines.get(start) else {
        return (None, start);
    };
    let Some(open_ticks) = fence_ticks(opener) else {
        return (None, start);
    };
    let mut content = Vec::new();
    let mut boundary = None;
    let mut index = start + 1;
    while index < lines.len() {
        let line = lines[index];
        if let Some(close_ticks) = fence_ticks(line)
            && close_ticks >= open_ticks
        {
            if !closes_gate_block(lines, index) {
                // This fence-sized line opens the next ticket's diagnostic, so
                // the current block is unterminated: resume at its first
                // section-like line without inventing an excerpt.
                return (None, boundary.unwrap_or(index));
            }
            let text = content.join("\n");
            if text.trim().is_empty() {
                return (None, index + 1);
            }
            return (Some(text), index + 1);
        }
        if boundary.is_none() && line.starts_with("## ") && begins_ticket_section(lines, index) {
            boundary = Some(index);
        }
        content.push(line);
        index += 1;
    }
    (None, boundary.unwrap_or(index))
}

/// Whether the fence line at `index` closes a well-formed gate diagnostic
/// rather than opening the next ticket's diagnostic.
///
/// A genuine closing fence never immediately follows `- Gate output:`, and it
/// ends its ticket section, so the next non-blank line is either the end of
/// the report or a structural `## ` ticket-section header. A fence-sized line
/// that opens a later ticket's block or is followed by excerpt content is not a
/// closing fence.
fn closes_gate_block(lines: &[&str], index: usize) -> bool {
    lines[index - 1].trim() != "- Gate output:"
        && lines[index + 1..]
            .iter()
            .enumerate()
            .find(|(_, line)| !line.trim().is_empty())
            .is_none_or(|(offset, line)| {
                line.starts_with("## ") && begins_ticket_section(lines, index + 1 + offset)
            })
}

/// Whether the line at `index` is one of the report's own `## ` ticket section
/// headers rather than heading-like text inside a gate diagnostic.
///
/// The report writer always follows a section header with the ticket's own
/// fields, so a heading whose next non-blank line opens a ticket field is
/// structural. Any other heading is gate content and stays in the excerpt.
fn begins_ticket_section(lines: &[&str], index: usize) -> bool {
    lines[index + 1..]
        .iter()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| {
            line.starts_with("- Title: ")
                || line.starts_with("- Status: ")
                || line.starts_with("- Ended: ")
                || line.starts_with("- Gate: ")
        })
}

fn flush_queue_failure(
    failures: &mut Vec<String>,
    id: &mut Option<String>,
    status: &mut Option<String>,
    ended: &mut Option<String>,
    gate: &mut Option<String>,
) {
    let Some(ticket) = id.take() else {
        return;
    };
    if status.as_deref() == Some("failed") {
        let ending = ended.take().unwrap_or_else(|| "failed".to_string());
        match gate.take().filter(|output| !output.trim().is_empty()) {
            Some(output) => failures.push(format!("{ticket}: {ending}; gate output: {output}")),
            None => failures.push(format!("{ticket}: {ending}")),
        }
    }
    *status = None;
    *ended = None;
    *gate = None;
}

/// Whether the validated triage report authorizes the queue: every draft ticket
/// classified, and every classification authorizes queue progress.
///
/// The report is the only authority. The check reads the typed report and never
/// the model's markdown or narration, so no prose can authorize a run the
/// boundary refused, and a single non-authorizing classification -- a ticket
/// needing a human answer, a missing answer, or a `wontfix` -- blocks the whole
/// set. A `done` classification authorizes progress and is recorded as already
/// completed work.
fn authorizes_queue(report: &TriageReport) -> bool {
    !report.tickets.is_empty()
        && report
            .tickets
            .iter()
            .all(|classification| classification.state.authorizes_queue())
}

/// Whether one valid report admits exactly one automated repair: it carries at
/// least one ready-for-human finding and no classification that only new
/// information or a human scope decision can resolve. A report with no
/// ready-for-human finding, or one carrying needs-info or wontfix, keeps the
/// existing blocked-report retry and never starts a repair.
fn repair_eligible(report: &TriageReport) -> bool {
    report
        .tickets
        .iter()
        .any(|classification| classification.state == TriageState::ReadyForHuman)
        && report.tickets.iter().all(|classification| {
            matches!(
                classification.state,
                TriageState::ReadyForAgent | TriageState::Done | TriageState::ReadyForHuman
            )
        })
}

/// How the bounded queue-and-review loop ended.
enum RunTermination {
    /// Ended on the queue's own outcome (or after a passing review for `Resolved`).
    Queue(orchestrator::Outcome),
    /// The full-suite transition gate between the queue and review failed and
    /// could not be repaired within the round bound.
    TransitionGateFailed {
        round: usize,
        command: String,
        reason: String,
    },
    /// The queue resolved, but the review pass ended without `finish_review`.
    ReviewIncomplete { reason: String },
    /// The last permitted review still emitted fix tickets, so its fix set is
    /// reported but never queued.
    ReviewCapReached { rounds: usize, findings: usize },
    /// The review circuit breaker stopped the loop because a finding re-opened
    /// after passing an intermediate round or stalled for consecutive rounds.
    ReviewCircuitBroken { round: usize, reason: String },
}

/// Outcome of the full-suite transition gate between a resolved queue round
/// and the review pass.
enum TransitionGate {
    /// No transition gate applies, or the full test suite exited 0.
    Passed,
    /// The transition gate failed and queued a repair ticket for the next
    /// queue round.
    Queued,
    /// The transition gate failed at the round or consecutive-failure cap.
    Terminated(RunTermination),
}

fn queue_round_outcome(outcome: &orchestrator::Outcome) -> QueueRoundOutcome {
    match outcome {
        orchestrator::Outcome::Resolved => QueueRoundOutcome::Resolved,
        orchestrator::Outcome::Incomplete => QueueRoundOutcome::Incomplete,
        orchestrator::Outcome::Stopped { .. } => QueueRoundOutcome::Stopped,
    }
}

/// The mutable state one queue/review loop accumulates: the accepted reviews,
/// the cumulative review artifact, the current queue set and both one-based
/// round numbers.
struct ReviewProgress {
    prior_completed: Vec<Ticket>,
    all_tickets: Vec<Ticket>,
    current_set: TicketSet,
    /// The validated triage report that authorized this loop, retained for every
    /// queue round -- the first, each review-generated fix round, and their
    /// retries -- so every matching ready ticket can carry its audit context.
    /// A caller that supplied no triage report retains `None` and sends every
    /// ticket alone.
    triage: Option<TriageReport>,
    reviews: Vec<ReviewReport>,
    review_markdown: String,
    review_round: usize,
    queue_round: usize,
    transition_failures: usize,
    /// How many actual repository-wide transition-gate commands this loop has
    /// invoked. The run-metrics finalizer reads this total; it is retained
    /// across consecutive-failure resets so repair attempts stay accounted for.
    transition_gate_runs: u64,
    /// How many actual transition-gate invocations returned an error, including
    /// invocations that queued a repair and the one that terminated the run.
    /// Like the run count, it survives the reset a passing gate applies to
    /// consecutive failures.
    transition_gate_failures: u64,
    /// Ordered queue-round records.
    queue_rounds: Vec<QueueRoundRecord>,
    /// Ordered review-round records.
    review_rounds: Vec<ReviewRoundMetrics>,
    /// The measured whole-millisecond duration of every transition-gate command
    /// this loop has invoked, accumulated saturatingly. Like the run count, it
    /// survives the reset a passing gate applies to consecutive failures.
    transition_gate_elapsed_ms: u64,
}

impl ReviewProgress {
    /// Partition the original draft set against the validated triage report,
    /// keeping draft order. Done tickets seed the prior-completed list; ready
    /// tickets form the initial queue set with only Done ids removed from their
    /// in-memory blockers. Every original ticket is retained for review and the
    /// summary's generated-id gate.
    fn new(set: TicketSet, triage: &TriageReport) -> ReviewProgress {
        let all_tickets = set.tickets.clone();
        let states: HashMap<&str, TriageState> = triage
            .tickets
            .iter()
            .map(|classification| (classification.ticket_id.trim(), classification.state))
            .collect();
        let done: HashSet<&str> = triage
            .tickets
            .iter()
            .filter(|classification| classification.state == TriageState::Done)
            .map(|classification| classification.ticket_id.trim())
            .collect();
        let mut prior_completed = Vec::new();
        let mut current = Vec::new();
        for ticket in set.tickets {
            match states.get(ticket.id.trim()) {
                Some(TriageState::Done) => prior_completed.push(ticket),
                Some(TriageState::ReadyForAgent) => {
                    let mut ticket = ticket;
                    ticket.blocked_by.retain(|id| !done.contains(id.trim()));
                    current.push(ticket);
                }
                // The validated report authorizes only these two states before
                // the loop starts, so no other state can reach the queue.
                Some(_) | None => {}
            }
        }
        ReviewProgress {
            prior_completed,
            all_tickets,
            current_set: TicketSet { tickets: current },
            triage: Some(triage.clone()),
            reviews: Vec::new(),
            review_markdown: String::new(),
            review_round: 0,
            queue_round: 0,
            transition_failures: 0,
            transition_gate_runs: 0,
            transition_gate_failures: 0,
            transition_gate_elapsed_ms: 0,
            queue_rounds: Vec::new(),
            review_rounds: Vec::new(),
        }
    }
}

/// One review round's caller-visible result.
enum ReviewRound {
    /// The review reported fixes, and they were written and queued.
    Queued,
    /// The review reported no fixes: the run passed.
    Passed,
    /// The review ended without a usable report, or the review cap was reached.
    Terminated(RunTermination),
}

/// What the queue/review loop leaves for the summary and the final step.
struct RunReview {
    termination: RunTermination,
    report: String,
    review_markdown: String,
    generated_ids: Vec<String>,
    queue_rounds: Vec<QueueRoundRecord>,
    review_rounds: Vec<ReviewRoundMetrics>,
    transition_gate: TransitionGateMetrics,
}

impl RunReview {
    /// Keep the loop's final queue report and cumulative review content, with
    /// the generated-id set built from every queued ticket and every accepted
    /// review report.
    fn terminated(
        termination: RunTermination,
        report: String,
        progress: &ReviewProgress,
    ) -> RunReview {
        RunReview {
            termination,
            report,
            review_markdown: progress.review_markdown.clone(),
            generated_ids: generated_ticket_ids(&progress.all_tickets, &progress.reviews),
            queue_rounds: progress.queue_rounds.clone(),
            review_rounds: progress.review_rounds.clone(),
            transition_gate: TransitionGateMetrics {
                runs: progress.transition_gate_runs,
                failures: progress.transition_gate_failures,
                elapsed_ms: progress.transition_gate_elapsed_ms,
            },
        }
    }
}

/// Every generated ticket id this run created, for the summary's id gate: every
/// queued ticket (original, transition-gate repair, and review fix), plus any
/// unqueued fix tickets from the final review report.
fn generated_ticket_ids(all_tickets: &[Ticket], reviews: &[ReviewReport]) -> Vec<String> {
    let mut ids: Vec<String> = all_tickets
        .iter()
        .map(|ticket| ticket.id.trim().to_string())
        .collect();
    for review in reviews {
        for ticket in &review.fixes {
            let id = ticket.id.trim().to_string();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// The repository-wide test command to run between a resolved queue round and
/// the review pass, when the project root declares a standard manifest.
fn transition_gate_command(root: &Path) -> Option<&'static str> {
    if root.join("Cargo.toml").is_file() {
        Some("cargo test")
    } else if root.join("package.json").is_file() {
        Some("npm test")
    } else {
        None
    }
}

/// The retained Unicode scalar-value cap on a transition-failure repair excerpt.
const TRANSITION_EXCERPT_CHARS: usize = 1_200;

/// Bounded excerpt of a failed transition-gate command's output. Empty output
/// keeps its canonical marker, short output survives trimming verbatim, and
/// oversized output prefers the extracted diagnostics -- so noisy trailing logs
/// can never crowd a real failure out of the repair ticket -- falling back to the
/// UTF-8-safe raw tail when the extractor recognizes nothing.
fn transition_failure_excerpt(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return "command exited non-zero with no output".to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= TRANSITION_EXCERPT_CHARS {
        return trimmed.to_string();
    }

    // The command runner prepends a synthetic `[ERROR: ...]` header to a failed
    // run. It is split off before extraction so it neither annexes the startup
    // banner under it nor masks an empty extraction, and it is re-attached only
    // when diagnostics were found.
    let (header, body) = split_verification_header(trimmed);
    let diagnostics = crate::tools::diagnostic_text(body);
    if diagnostics.is_empty() {
        let tail: String = chars[chars.len() - TRANSITION_EXCERPT_CHARS..]
            .iter()
            .collect();
        return format!("...{tail}");
    }
    let combined = match header {
        Some(header) => format!("{header}\n{diagnostics}"),
        None => diagnostics,
    };
    if combined.chars().count() <= TRANSITION_EXCERPT_CHARS {
        return combined;
    }
    let head: String = combined.chars().take(TRANSITION_EXCERPT_CHARS).collect();
    format!("{head}...")
}

/// Split a leading verification header off the trimmed command output. Only the
/// first line is eligible, and only in the `[ERROR: ...]` form the command runner
/// emits; any other output is handed back untouched as the body.
fn split_verification_header(trimmed: &str) -> (Option<&str>, &str) {
    let Some((first_line, rest)) = trimmed.split_once('\n') else {
        return (None, trimmed);
    };
    if first_line.starts_with("[ERROR: ") && first_line.ends_with(']') {
        (Some(first_line), rest)
    } else {
        (None, trimmed)
    }
}

/// Build a synthetic repair ticket when the full-suite transition gate fails
/// after a queue round's narrow gates all passed.
fn transition_fix_ticket(queue_round: usize, command: &str, excerpt: &str) -> Ticket {
    Ticket {
        id: format!("g{queue_round}-1-fix-full-test-suite"),
        blocked_by: Vec::new(),
        blocks: Vec::new(),
        title: format!("Fix full test suite regression ({command})"),
        objective: format!(
            "The ticket queue resolved its narrow verification gates, but the full-suite \
             transition gate `{command}` failed before review. Fix the regression so \
             `{command}` exits 0."
        ),
        acceptance_criteria: vec![format!(
            "The full test suite command `{command}` exits with code 0."
        )],
        prerequisites_assumed: format!(
            "Queue round {queue_round} completed, and `{command}` failed with:\n{excerpt}"
        ),
        out_of_scope: vec!["Unrelated features outside the specification.".to_string()],
        scope_of_changes: vec![format!(
            "Resolve the cross-suite regression reported by `{command}`."
        )],
        // A transition gate excerpt carries no source-code test that could be
        // authored from it, so the repair ticket deliberately claims none.
        test_expectations: Vec::new(),
        verification_gate: command.to_string(),
    }
}

/// Whether `report` contains a finding matching `finding` by id or by
/// normalized `(category, target)`.
fn report_matches_finding(report: &ReviewReport, finding: &crate::review::ReviewFinding) -> bool {
    let id = finding.id.trim();
    let category = finding.category.trim();
    let target = finding.target.trim();
    report.findings.iter().any(|prior| {
        prior.id.trim().eq_ignore_ascii_case(id)
            || (prior.category.trim().eq_ignore_ascii_case(category)
                && prior.target.trim().eq_ignore_ascii_case(target))
    })
}

/// Detect a finding that was reported in an earlier round, disappeared in the
/// immediately preceding round, and re-opened in `current`.
fn reopened_finding(prior_reviews: &[ReviewReport], current: &ReviewReport) -> Option<String> {
    let [older @ .., previous] = prior_reviews else {
        return None;
    };
    if older.is_empty() {
        return None;
    }
    current.findings.iter().find_map(|finding| {
        let reopened = !report_matches_finding(previous, finding)
            && older
                .iter()
                .any(|report| report_matches_finding(report, finding));
        reopened.then(|| {
            format!(
                "finding `{}` on `{}` re-opened after passing an intermediate review round",
                finding.id.trim(),
                finding.target.trim()
            )
        })
    })
}

/// Detect a finding that has remained unresolved for
/// [`MAX_STALLED_REVIEW_ROUNDS`] consecutive review rounds.
fn stalled_finding(prior_reviews: &[ReviewReport], current: &ReviewReport) -> Option<String> {
    let needed = MAX_STALLED_REVIEW_ROUNDS - 1;
    if prior_reviews.len() < needed {
        return None;
    }
    let window = &prior_reviews[prior_reviews.len() - needed..];
    current.findings.iter().find_map(|finding| {
        let stalled = window
            .iter()
            .all(|report| report_matches_finding(report, finding));
        stalled.then(|| {
            format!(
                "finding `{}` on `{}` remained unresolved for {MAX_STALLED_REVIEW_ROUNDS} \
                 consecutive review rounds",
                finding.id.trim(),
                finding.target.trim()
            )
        })
    })
}

/// Check whether `current` trips the review circuit breaker against
/// `prior_reviews`.
fn review_circuit_breaker(
    prior_reviews: &[ReviewReport],
    current: &ReviewReport,
) -> Option<String> {
    reopened_finding(prior_reviews, current).or_else(|| stalled_finding(prior_reviews, current))
}

/// The phase name and concise detail handed to `downstream_retry` for a
/// non-passing run termination.
fn retry_termination_detail(termination: &RunTermination, report: &str) -> (&'static str, String) {
    match termination {
        RunTermination::Queue(outcome) => ("queue", queue_retry_detail(outcome, report)),
        RunTermination::TransitionGateFailed {
            round,
            command,
            reason,
        } => (
            "queue",
            format!("transition gate `{command}` failed after queue round {round}: {reason}"),
        ),
        RunTermination::ReviewIncomplete { reason } => {
            ("review", format!("did not complete: {reason}"))
        }
        RunTermination::ReviewCapReached { rounds, findings } => (
            "review",
            format!("still reported {findings} unresolved finding(s) after {rounds} review rounds"),
        ),
        RunTermination::ReviewCircuitBroken { round, reason } => (
            "review",
            format!("circuit breaker stopped the run on review round {round} ({reason})"),
        ),
    }
}

/// Format the run termination in the terms the summary pass receives.
fn termination_outcome(termination: &RunTermination) -> String {
    match termination {
        RunTermination::Queue(outcome) => queue_outcome(outcome),
        RunTermination::TransitionGateFailed {
            round,
            command,
            reason,
        } => format!(
            "Incomplete: the queue completed its tickets in round {round}, but the full-suite \
             transition gate `{command}` failed before review: {reason}."
        ),
        RunTermination::ReviewIncomplete { reason } => format!(
            "Incomplete: the queue completed every ticket, but the review pass did not complete: \
             {reason}."
        ),
        RunTermination::ReviewCapReached { rounds, findings } => format!(
            "Incomplete: the review pass still reported {findings} unresolved finding(s) after \
             the maximum of {rounds} review rounds."
        ),
        RunTermination::ReviewCircuitBroken { round, reason } => format!(
            "Incomplete: the review circuit breaker stopped the run on review round {round} \
             ({reason})."
        ),
    }
}

/// The queue's outcome in the terms the summary pass is handed: its
/// classification, and -- for a stopped queue -- the ticket it stopped on and
/// the reason, so the pass knows how far the run got instead of guessing from
/// the report alone.
fn queue_outcome(outcome: &orchestrator::Outcome) -> String {
    match outcome {
        orchestrator::Outcome::Resolved => {
            "Resolved: the queue completed every ticket.".to_string()
        }
        orchestrator::Outcome::Incomplete => {
            "Incomplete: the queue drained without completing every ticket; the report below \
             names what failed, what was blocked and what was never reached."
                .to_string()
        }
        orchestrator::Outcome::Stopped { ticket, reason } => {
            let ticket = ticket.trim();
            if ticket.is_empty() {
                format!(
                    "Stopped: the queue stopped before it could drain, before any ticket \
                     started, and no ticket is named: {reason}"
                )
            } else {
                format!(
                    "Stopped: the queue stopped before it could drain, on ticket `{ticket}`: \
                     {reason}"
                )
            }
        }
    }
}

/// Write the canonical summary text to `coordinator` as one unmodified
/// multi-line message.
///
/// The artifact ends with exactly one LF and [`OutputCoordinator`] supplies the
/// line terminator of every message it writes, so the payload is the artifact's
/// own bytes without that final LF and nothing else is transformed. What lands
/// on screen is therefore the artifact itself, once.
fn emit_summary<S: OutputSink>(
    coordinator: &mut OutputCoordinator<S>,
    text: &str,
) -> io::Result<()> {
    let payload = text.strip_suffix('\n').unwrap_or(text);
    coordinator.stdout_markdown(payload)
}

/// Write one run artifact and name it on the console. The artifact name is the
/// one a write failure reports; the console label is the phase's own.
fn write_artifact(
    dir: &Path,
    name: &str,
    text: &str,
    artifact: &'static str,
    label: &str,
) -> Result<PathBuf, Step> {
    let path =
        write_handoff(dir, name, text).map_err(|error| Step::WriteFailed { artifact, error })?;
    let _ = status::shared().stdout_log(&format!("[INFO] {label} {}", path.display()));
    Ok(path)
}

/// Write one ticket file per ticket, in the order the tickets were emitted.
fn write_tickets(tickets_dir: &Path, tickets: &[Ticket]) -> Result<(), Step> {
    for ticket in tickets {
        write_artifact(
            tickets_dir,
            &ticket.file_name(),
            &ticket.to_markdown(),
            "ticket",
            "ticket written to",
        )?;
    }
    Ok(())
}

/// Replace the ticket artifacts with the complete repaired set: remove every
/// existing regular Markdown ticket file first -- including the files of ids a
/// rename or removal left behind -- then write one rendered file per repaired
/// ticket. Non-Markdown files and directories in the ticket directory are not
/// ticket artifacts and are preserved.
fn replace_tickets(tickets_dir: &Path, tickets: &[Ticket]) -> Result<(), Step> {
    remove_markdown_tickets(tickets_dir)?;
    write_tickets(tickets_dir, tickets)
}

/// Remove the regular files with an exact `.md` extension from the ticket
/// directory. A directory or a non-Markdown file is left exactly where it is.
fn remove_markdown_tickets(tickets_dir: &Path) -> Result<(), Step> {
    let entries = match fs::read_dir(tickets_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(Step::WriteFailed {
                artifact: "ticket",
                error,
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| Step::WriteFailed {
            artifact: "ticket",
            error,
        })?;
        let file_type = entry.file_type().map_err(|error| Step::WriteFailed {
            artifact: "ticket",
            error,
        })?;
        let is_markdown = entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "md");
        if file_type.is_file() && is_markdown {
            fs::remove_file(entry.path()).map_err(|error| Step::WriteFailed {
                artifact: "ticket",
                error,
            })?;
        }
    }
    Ok(())
}

/// Write one handoff artifact into `dir`. One directory per handoff, so every
/// revision of the plan, its specification and its tickets is preserved rather
/// than overwritten (the ticket files go into the `tickets` subdirectory).
/// Returns the path so the caller can name the file on the console.
fn write_handoff(dir: &Path, name: &str, text: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    ignore_run_artifacts(dir)?;
    let path = dir.join(name);
    fs::write(&path, text)?;
    Ok(path)
}

/// Ensure the exact `.ejaj` ancestor of `dir` carries a self-ignoring
/// `.gitignore` with exactly `*\n`, so a run's artifacts never surface as
/// untracked changes in the target repository. Only a component whose whole
/// name is `.ejaj` matches: a lookalike such as `.ejaj-extra` is an ordinary
/// destination and is left alone. An existing regular ignore file is never
/// repaired or overwritten; any other entry at that path makes creation fail.
/// The destination directory must already exist, so the ignore file is created
/// after it and before any artifact lands inside it.
fn ignore_run_artifacts(dir: &Path) -> io::Result<()> {
    let Some(ejaj) = ejaj_ancestor(dir) else {
        return Ok(());
    };
    let ignore = ejaj.join(".gitignore");
    if !ignore.is_file() {
        fs::write(&ignore, "*\n")?;
    }
    Ok(())
}

/// The path through the exact `.ejaj` component of `dir`, resolved from the
/// path components so relative and absolute destinations behave alike.
fn ejaj_ancestor(dir: &Path) -> Option<PathBuf> {
    let mut ancestor = PathBuf::new();
    for component in dir.components() {
        ancestor.push(component.as_os_str());
        if component.as_os_str() == ".ejaj" {
            return Some(ancestor);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::OutputKind;
    use std::time::Duration;

    /// A sink that records the bytes written to stdout, so the exact payload the
    /// coordinator is handed can be asserted without touching the real streams.
    #[derive(Default)]
    struct RecordingSink {
        stdout: String,
        stdout_terminal: bool,
    }

    impl OutputSink for RecordingSink {
        fn write_stdout(&mut self, bytes: &str) -> io::Result<()> {
            self.stdout.push_str(bytes);
            Ok(())
        }

        fn stdout_is_terminal(&self) -> bool {
            self.stdout_terminal
        }

        fn flush_stdout(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn write_stderr(&mut self, _bytes: &str) -> io::Result<()> {
            Ok(())
        }

        fn flush_stderr(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The printed summary is the artifact itself, once: the payload is the
    /// canonical text without its terminal LF, and the coordinator's own line
    /// terminator supplies that LF -- so what reaches stdout is byte for byte
    /// what `change-summary.md` holds, and nothing else is transformed.
    #[test]
    fn when_emitting_summary_given_validated_answer_then_preserves_canonical_bytes_once() {
        let text = "feat(api): add retry backoff\n\nA body line.\n\nCo-authored-by: Ada Lovelace <ada@example.com>\n";
        let mut out = OutputCoordinator::new(RecordingSink::default());

        emit_summary(&mut out, text).expect("the write succeeds");

        assert_eq!(
            out.sink().stdout,
            text,
            "the whole multi-line summary must be written, once"
        );
        assert_eq!(
            out.last(),
            Some(OutputKind::Log),
            "the summary is one framed message"
        );
    }

    /// Core entry-point / contract: with a terminal sink, the canonical summary
    /// is printer-rendered through the Markdown route exactly once and still
    /// counts as one ordinary log message.
    #[test]
    fn when_summary_is_emitted_given_terminal_sink_then_styled_markdown_is_emitted_once_as_a_log() {
        let text = "Summary title\n\nBody text.\n";
        let mut out = OutputCoordinator::new(RecordingSink {
            stdout_terminal: true,
            ..Default::default()
        });

        emit_summary(&mut out, text).expect("the write succeeds");

        assert_eq!(
            out.sink().stdout,
            "\u{1b}[38;2;192;202;245mSummary title\u{1b}[39m\n\n\u{1b}[38;2;192;202;245mBody text.\u{1b}[39m\n",
            "the canonical summary must be printer-rendered once with the coordinator terminator"
        );
        assert_eq!(
            out.sink().stdout.matches("Summary title").count(),
            1,
            "the summary title is emitted exactly once"
        );
        assert_eq!(
            out.sink().stdout.matches("Body text.").count(),
            1,
            "the summary body is emitted exactly once"
        );
        assert_eq!(
            out.last(),
            Some(OutputKind::Log),
            "the summary is still one framed log message"
        );
    }

    /// The accepted publication path: a final answer the summary validator
    /// accepts is published once, in canonical form, and nothing else emits it.
    /// Combined with the loop-boundary policy that withholds the summary final
    /// turn from narration, this is the only emission the accepted text gets.
    #[test]
    fn when_summary_is_accepted_given_final_answer_then_emits_canonical_text_once() {
        let answer = "feat(api): add retry backoff\n\nRetry the call twice so a flaky endpoint stops failing the run.\n";
        let canonical = summary::canonicalize(answer).expect("the answer is a valid summary");
        let mut out = OutputCoordinator::new(RecordingSink::default());

        emit_summary(&mut out, &canonical).expect("the write succeeds");

        assert_eq!(
            out.sink().stdout,
            canonical,
            "the accepted canonical bytes reach stdout unchanged"
        );
        assert_eq!(
            out.sink()
                .stdout
                .matches("feat(api): add retry backoff")
                .count(),
            1,
            "the accepted summary is emitted exactly once"
        );
        assert_eq!(
            out.sink().stdout.matches("Retry the call twice").count(),
            1,
            "the body is emitted once as well"
        );
    }

    /// CRLF is normalized to LF before the write, and the print is the
    /// artifact: the canonical text of a CRLF answer for a header, a body and a
    /// footer is what the file holds and -- minus the coordinator's terminator
    /// -- what the screen gets.
    #[test]
    fn a_crlf_answer_is_canonicalized_once_for_the_file_and_the_screen() {
        let answer = "feat(api): add retry backoff\r\n\r\nFirst line.  \r\nSecond line.\r\n\r\nCo-authored-by: Ada Lovelace <ada@example.com>\r\n";
        let canonical = summary::canonicalize(answer).expect("the answer is a valid summary");

        assert_eq!(
            canonical,
            "feat(api): add retry backoff\n\nFirst line.\nSecond line.\n\nCo-authored-by: Ada Lovelace <ada@example.com>\n"
        );
        assert!(!canonical.contains('\r'), "the artifact is LF only");

        let mut out = OutputCoordinator::new(RecordingSink::default());
        emit_summary(&mut out, &canonical).expect("the write succeeds");
        assert_eq!(
            out.sink().stdout,
            canonical,
            "the printed summary is the artifact itself"
        );
    }
    /// The only edit is the dropped terminal LF: every other byte of a canonical
    /// summary -- internal blank lines and a footer included -- survives, and a
    /// text that arrives without its LF is written as it stands.
    #[test]
    fn the_summary_payload_loses_only_the_terminal_lf() {
        let mut out = OutputCoordinator::new(RecordingSink::default());
        emit_summary(&mut out, "test(pipeline): a header\n\nBody.\n").unwrap();
        assert_eq!(out.sink().stdout, "test(pipeline): a header\n\nBody.\n");

        let mut out = OutputCoordinator::new(RecordingSink::default());
        emit_summary(&mut out, "test(pipeline): a header\n\nBody.").unwrap();
        assert_eq!(out.sink().stdout, "test(pipeline): a header\n\nBody.\n");
    }

    /// The outcome half of the summary's input names the queue's own
    /// classification, and for a stopped queue the ticket it stopped on and the
    /// reason it gave.
    #[test]
    fn the_summary_outcome_names_the_stopped_ticket_and_its_reason() {
        let resolved = queue_outcome(&orchestrator::Outcome::Resolved);
        assert!(resolved.contains("Resolved"), "{resolved}");

        let incomplete = queue_outcome(&orchestrator::Outcome::Incomplete);
        assert!(incomplete.contains("Incomplete"), "{incomplete}");

        let stopped = queue_outcome(&orchestrator::Outcome::Stopped {
            ticket: "2-second".to_string(),
            reason: "could not persist the queue status: disk full".to_string(),
        });
        assert!(stopped.contains("Stopped"), "{stopped}");
        assert!(stopped.contains("2-second"), "{stopped}");
        assert!(
            stopped.contains("could not persist the queue status: disk full"),
            "{stopped}"
        );

        // A queue that stopped before any ticket started names no ticket, and
        // says so rather than naming an empty one.
        let stopped = queue_outcome(&orchestrator::Outcome::Stopped {
            ticket: String::new(),
            reason: "could not persist the queue status: disk full".to_string(),
        });
        assert!(stopped.contains("no ticket is named"), "{stopped}");
        assert!(!stopped.contains("``"), "{stopped}");
    }

    /// Create a fresh temporary directory for one handoff test, so no test can
    /// observe another test's artifacts or ignore files.
    fn scratch_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ejaj-pipeline-test-{}-{id}-{label}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir should be creatable");
        dir
    }

    /// Core entry-point behavior, minimum valid boundary: a handoff beneath the
    /// exact `.ejaj` ancestor prepares its destination, writes the exact
    /// self-ignoring bytes into that ancestor and then writes the artifact.
    #[test]
    fn when_writing_handoff_given_ejaj_destination_then_creates_exact_ignore_file() {
        let root = scratch_dir("handoff-ejaj");
        let dir = root.join(".ejaj").join("run-1");
        let text = "# Plan\n";

        let path = write_handoff(&dir, "plan.md", text).expect("the handoff should be written");

        assert_eq!(path, dir.join("plan.md"));
        assert!(dir.is_dir(), "the destination directory must be prepared");
        assert_eq!(
            fs::read(root.join(".ejaj").join(".gitignore")).unwrap(),
            b"*\n".as_slice(),
            "the matching .ejaj ancestor must own exactly the self-ignoring bytes"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            text.as_bytes(),
            "the handoff contents must be written after the ignore file"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract and invariant, malformed ignore path: a directory where the
    /// `.ejaj` ignore file belongs fails the handoff through the existing I/O
    /// error path, so no artifact claims to have been written. A directory
    /// obstructs creation on every runner, unlike a permission bit that an
    /// elevated runner can ignore.
    #[test]
    fn when_writing_handoff_given_unwritable_ejaj_ignore_path_then_returns_io_error_without_artifact()
     {
        let root = scratch_dir("handoff-unwritable-ignore");
        let ejaj = root.join(".ejaj");
        let dir = ejaj.join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(ejaj.join(".gitignore")).unwrap();

        let error = write_handoff(&dir, "plan.md", "plan")
            .expect_err("a directory at the ignore path must fail the handoff write");

        assert_eq!(
            error.kind(),
            io::ErrorKind::IsADirectory,
            "the existing I/O error path must carry the obstruction: {error}"
        );
        assert!(
            !dir.join("plan.md").exists(),
            "a failed ignore preparation must not leave an artifact behind"
        );
        assert!(
            ejaj.join(".gitignore").is_dir(),
            "the failed writer must neither repair nor replace the obstructing directory"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract and invariant: an existing regular ignore file is preserved
    /// byte for byte rather than repaired or overwritten.
    #[test]
    fn when_writing_handoff_given_existing_regular_ignore_file_then_preserves_contents() {
        let root = scratch_dir("handoff-existing-ignore");
        let ejaj = root.join(".ejaj");
        let dir = ejaj.join("run");
        fs::create_dir_all(&ejaj).unwrap();
        fs::write(ejaj.join(".gitignore"), "keep this ignore line\n").unwrap();

        let path = write_handoff(&dir, "spec.md", "spec").expect("the handoff should be written");

        assert_eq!(
            fs::read_to_string(ejaj.join(".gitignore")).unwrap(),
            "keep this ignore line\n",
            "an existing regular ignore file must not be replaced"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "spec");

        let _ = fs::remove_dir_all(&root);
    }

    /// Contract and invariant, minimum valid boundary: ordinary destinations
    /// and lookalike component names never gain an ignore file.
    #[test]
    fn when_writing_handoff_given_destination_without_exact_ejaj_component_then_leaves_ignore_files_unchanged()
     {
        let root = scratch_dir("handoff-no-ejaj");
        let ordinary = root.join("artifacts").join("run");
        write_handoff(&ordinary, "plan.md", "plan")
            .expect("the ordinary handoff should be written");
        assert!(
            !ordinary.join(".gitignore").exists(),
            "an ordinary destination must not gain an ignore file"
        );
        assert!(
            !root.join(".gitignore").exists(),
            "an ordinary destination must not change a parent ignore file"
        );

        let lookalike = root.join(".ejaj-extra").join("run");
        write_handoff(&lookalike, "spec.md", "spec")
            .expect("the lookalike handoff should be written");
        assert!(
            !lookalike.join(".gitignore").exists(),
            "a lookalike component must not gain an ignore file"
        );
        assert!(
            !root.join(".ejaj-extra").join(".gitignore").exists(),
            "a lookalike component must not be matched as .ejaj"
        );
        assert!(
            !root.join(".ejaj").exists(),
            "a lookalike component must not create a real .ejaj ancestor"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Ordering contract: the destination and its ignore file are prepared
    /// before the artifact write, so a failed artifact write still leaves the
    /// destination self-ignoring. The obstruction is a directory at the
    /// artifact path, which fails on every runner rather than only when the
    /// runner lacks the privilege to write.
    #[test]
    fn when_writing_handoff_given_unwritable_artifact_path_then_prepares_ignore_before_the_artifact()
     {
        let root = scratch_dir("handoff-ordering");
        let ejaj = root.join(".ejaj");
        let dir = ejaj.join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(dir.join("plan.md")).unwrap();

        let result = write_handoff(&dir, "plan.md", "plan");

        assert!(
            result.is_err(),
            "a directory at the artifact path must report the artifact write failure"
        );
        assert_eq!(
            fs::read(ejaj.join(".gitignore")).unwrap(),
            b"*\n".as_slice(),
            "ignore preparation must precede the artifact write"
        );
        assert!(
            dir.join("plan.md").is_dir(),
            "the failed artifact must not replace the obstructing directory"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// A scripted transport for the plan interview: every request is answered
    /// with one plain assistant turn, so the interview ends without a handoff.
    #[derive(Default)]
    struct PlanTurnEndTransport {
        requests: std::sync::atomic::AtomicUsize,
    }

    impl crate::api::Transport for PlanTurnEndTransport {
        fn send(
            &self,
            _outgoing: &crate::api::Outgoing,
        ) -> Result<crate::api::RawResponse, crate::api::CallError> {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::api::RawResponse {
                status: 200,
                body: serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "I need more detail before I can plan.",
                            "tool_calls": [],
                        }
                    }]
                })
                .to_string(),
            })
        }
    }

    /// Initialize a clean temporary Git repository at `root`. Git and the
    /// filesystem stay real; only the provider transport is scripted.
    fn init_clean_repository(root: &Path) {
        let output = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(root)
            .output()
            .expect("git must be runnable");
        assert!(
            output.status.success(),
            "git init must succeed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Core entry-point behavior: the plan interview ending its turn without a
    /// handoff is a plan-conversation retry. No downstream agent is asked, and
    /// no run artifact is written.
    #[test]
    fn when_plan_interview_ends_given_no_handoff_then_returns_retry_without_artifacts() {
        let root = scratch_dir("plan-turn-end");
        init_clean_repository(&root);
        let transport = std::sync::Arc::new(PlanTurnEndTransport::default());
        let config = Config::new(
            "https://provider.test/v1/chat/completions",
            "scripted-model",
            None,
        )
        .with_transport(transport.clone());
        let dir = root.join(".ejaj").join("run-1");
        let mut pipeline = Pipeline::new(&config, "test scope", &root);

        let step = pipeline.ask("Plan a small change.", &dir);

        assert!(
            matches!(step, Step::Retry),
            "a plan turn end retries: {step:?}"
        );
        assert_eq!(
            transport.requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the plan interview may be asked"
        );
        assert!(
            !dir.exists(),
            "a plan turn end must not create a run directory"
        );
        assert!(!dir.join("plan.md").exists());
        assert!(!dir.join("spec.md").exists());
        assert!(!dir.join("tickets").exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// A scripted monotonic clock: every reading is the next pre-scripted
    /// point, so the run's start, each plan ask interval and the final reading
    /// are known literals. An extra reading fails loudly instead of silently
    /// shifting the expected values.
    struct ScriptedClock {
        readings: std::sync::Mutex<std::collections::VecDeque<Duration>>,
    }

    impl crate::timing::Clock for ScriptedClock {
        fn now(&self) -> Duration {
            self.readings
                .lock()
                .expect("the scripted clock is not poisoned")
                .pop_front()
                .expect("the pipeline reads the clock exactly as many times as scripted")
        }
    }

    /// A transport that ends the first two plan asks without a handoff and
    /// hands over the fixture on the third; every later request is a plain
    /// assistant turn, so the spec pass stops and the run returns to the plan.
    struct RepeatingPlanTransport {
        requests: std::sync::atomic::AtomicUsize,
        plan_markdown: String,
    }

    impl crate::api::Transport for RepeatingPlanTransport {
        fn send(
            &self,
            _outgoing: &crate::api::Outgoing,
        ) -> Result<crate::api::RawResponse, crate::api::CallError> {
            let request = self
                .requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let body = if request == 3 {
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_plan_handoff",
                                "type": "function",
                                "function": {
                                    "name": "finish_plan",
                                    "arguments": serde_json::json!({
                                        "plan": self.plan_markdown
                                    })
                                    .to_string(),
                                },
                            }],
                        }
                    }]
                })
            } else {
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "I need more detail before I can plan.",
                            "tool_calls": [],
                        }
                    }]
                })
            };
            Ok(crate::api::RawResponse {
                status: 200,
                body: body.to_string(),
            })
        }
    }

    /// Contract and invariant: repeated plan asks on the same pipeline
    /// accumulate the nonblank interview turns and both ask intervals, while
    /// the run clock starts at the first ask after preflight and spans the
    /// handoff ask and the interactive time between asks.
    #[test]
    fn when_plan_interview_repeats_given_same_pipeline_then_accumulates_nonblank_turns_and_ask_time()
     {
        let root = scratch_dir("plan-accumulation");
        init_clean_repository(&root);
        let plan = Plan {
            goal: "Keep the change small".to_string(),
            decisions: vec![crate::plan_document::PlanDecision {
                title: "Reuse the existing path".to_string(),
                detail: "No new module is introduced.".to_string(),
            }],
            defaults: vec!["Keep the current behavior.".to_string()],
            constraints: vec!["Do not change the repository.".to_string()],
            open_questions: Vec::new(),
        };
        let transport = std::sync::Arc::new(RepeatingPlanTransport {
            requests: std::sync::atomic::AtomicUsize::new(0),
            plan_markdown: plan.to_markdown(),
        });
        let config = Config::new(
            "https://provider.test/v1/chat/completions",
            "scripted-model",
            None,
        )
        .with_transport(transport);
        let clock = ScriptedClock {
            readings: std::sync::Mutex::new(std::collections::VecDeque::from([
                Duration::from_millis(0),
                Duration::from_millis(0),
                Duration::from_millis(1_000),
                Duration::from_millis(2_000),
                Duration::from_millis(2_500),
                Duration::from_millis(3_000),
                Duration::from_millis(4_000),
                Duration::from_millis(4_000),
                Duration::from_millis(5_000),
                Duration::from_millis(7_500),
            ])),
        };
        let dir = root.join(".ejaj").join("run-1");
        let mut pipeline = Pipeline::new_with_clock(&config, "test scope", &root, Box::new(clock));

        assert!(
            matches!(pipeline.ask("   \n\t", &dir), Step::Retry),
            "a blank interview line ends the plan turn without a handoff"
        );
        assert!(
            !dir.exists(),
            "a pre-handoff turn end creates no run directory"
        );
        assert!(
            matches!(pipeline.ask("Add a small guard.", &dir), Step::Retry),
            "the second interview line also ends without a handoff"
        );
        assert!(
            matches!(
                pipeline.ask("Hand over the agreed plan.", &dir),
                Step::Retry
            ),
            "the handoff's spec stop returns to the plan"
        );

        let metrics: crate::metrics::RunMetrics =
            serde_json::from_slice(&fs::read(dir.join("metrics.json")).expect("metrics exist"))
                .expect("the metrics document is valid JSON");
        assert_eq!(
            metrics.plan_interview.turns, 2,
            "only the two nonblank plan turns count as interview turns"
        );
        assert_eq!(
            metrics.plan_interview.elapsed_ms, 2_500,
            "the three plan ask intervals accumulate"
        );
        assert_eq!(
            metrics.elapsed_ms, 7_500,
            "the run clock starts at the first plan ask and spans the handoff and interactive time"
        );
        let spec = metrics
            .spec_pass
            .expect("the reached spec pass is recorded");
        assert_eq!(
            spec.elapsed_ms, 1_000,
            "the spec pass reports its own measured interval"
        );
        assert!(spec.retried);
        assert_eq!(
            spec.retry_reason.as_deref(),
            Some("ended its turn"),
            "the first spec turn end is the retry reason"
        );
        assert!(!spec.succeeded, "the exhausted spec pass did not hand off");
        assert_eq!(
            spec.outcome,
            crate::metrics::PassOutcome::TurnEnd,
            "both spec attempts ended their turn without handing off"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Regression: a relative session directory resolves against the pipeline's
    /// project root for both trajectory collection and metrics persistence.
    #[test]
    fn when_finalizing_post_handoff_run_given_relative_session_path_then_collects_trajectories_under_root()
     {
        let root = scratch_dir("relative-finalization");
        let relative = PathBuf::from(".ejaj/rel-run");
        let trajectories = root.join(&relative).join("trajectories");
        fs::create_dir_all(&trajectories).unwrap();
        fs::write(
            trajectories.join("a-mid.traj.json"),
            serde_json::to_vec(&serde_json::json!({
                "phase": "code",
                "role": "mid",
                "model": "scripted-model",
                "steps_taken": 3,
                "exit_status": "complete",
                "messages": [],
                "telemetry": {
                    "provider_send_attempts": 4,
                    "transient_retries": 1,
                    "token_usage": {
                        "input_tokens": 10,
                        "cached_input_tokens": 2,
                        "output_tokens": 5,
                        "reasoning_tokens": 1
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let config = Config::new(
            "https://provider.test/v1/chat/completions",
            "scripted-model",
            None,
        );
        let mut pipeline = Pipeline::new(&config, "test scope", &root);
        let step = pipeline.finalize_run(&relative, Step::Complete);
        assert!(matches!(step, Step::Complete));

        let metrics: crate::metrics::RunMetrics = serde_json::from_slice(
            &fs::read(root.join(&relative).join("metrics.json")).expect("metrics exist"),
        )
        .expect("the persisted metrics document is valid JSON");
        assert_eq!(metrics.http_requests, 4);
        assert_eq!(metrics.http_retries, 1);
        assert_eq!(metrics.provider_roles.len(), 1);
        assert_eq!(metrics.provider_roles[0].role, "mid");
        assert_eq!(metrics.provider_roles[0].steps, 3);

        let _ = fs::remove_dir_all(&root);
    }

    fn sample_scorecard() -> crate::review::ReviewScorecard {
        crate::review::ReviewScorecard {
            keeper_coverage: "ok".to_string(),
            sediment_and_coupling: "ok".to_string(),
            inferred_assumptions: "ok".to_string(),
            boundary_matrix: "ok".to_string(),
            code_and_scope: "ok".to_string(),
        }
    }

    fn sample_fix_ticket(id: &str) -> Ticket {
        Ticket {
            id: id.to_string(),
            blocked_by: Vec::new(),
            blocks: Vec::new(),
            title: "Fix boundary defect".to_string(),
            objective: "Resolve the boundary defect reported in review.".to_string(),
            acceptance_criteria: vec!["The boundary case passes.".to_string()],
            prerequisites_assumed: "Existing module is present.".to_string(),
            out_of_scope: vec!["None.".to_string()],
            scope_of_changes: vec!["Update the boundary handler.".to_string()],
            test_expectations: vec![
                "when_handling_boundary_given_edge_input_then_preserves_invariant".to_string(),
            ],
            verification_gate: "cargo test".to_string(),
        }
    }

    fn sample_review_report(
        finding_id: &str,
        category: &str,
        target: &str,
        ticket_id: &str,
    ) -> ReviewReport {
        ReviewReport {
            scorecard: sample_scorecard(),
            findings: vec![crate::review::ReviewFinding {
                id: finding_id.to_string(),
                category: category.to_string(),
                target: target.to_string(),
                detail: "Defect detail.".to_string(),
            }],
            fixes: vec![sample_fix_ticket(ticket_id)],
        }
    }

    #[test]
    fn when_checking_review_bounds_given_ten_round_contract_then_exposes_nine_fix_queues_and_ten_reviews()
     {
        assert_eq!(MAX_FIX_QUEUE_ROUNDS, 9);
        assert_eq!(MAX_REVIEW_ROUNDS, 10);
        assert_eq!(MAX_STALLED_REVIEW_ROUNDS, 3);
    }

    #[test]
    fn when_checking_review_history_given_reopened_finding_then_trips_circuit_breaker() {
        let r1 = sample_review_report("f1-click", "boundary-matrix", "src/ui/appView.ts", "r1-1");
        let r2 = sample_review_report("f2-clock", "contract", "src/ui/timer.ts", "r2-1");
        let r3 = sample_review_report("f1-click", "boundary-matrix", "src/ui/appView.ts", "r3-1");

        let reason = review_circuit_breaker(&[r1, r2], &r3)
            .expect("a finding that re-opens after passing round 2 must trip the circuit breaker");
        assert!(reason.contains("f1-click"), "{reason}");
        assert!(reason.contains("re-opened"), "{reason}");
    }

    #[test]
    fn when_checking_review_history_given_stalled_finding_across_three_rounds_then_trips_circuit_breaker()
     {
        let r1 = sample_review_report("f1-click", "boundary-matrix", "src/ui/appView.ts", "r1-1");
        let r2 = sample_review_report("f2-click", "boundary-matrix", "src/ui/appView.ts", "r2-1");
        let r3 = sample_review_report("f3-click", "boundary-matrix", "src/ui/appView.ts", "r3-1");

        assert!(
            review_circuit_breaker(std::slice::from_ref(&r1), &r2).is_none(),
            "two consecutive rounds on the same target must still allow one more fix attempt"
        );
        let reason = review_circuit_breaker(&[r1, r2], &r3)
            .expect("three consecutive rounds on the same category and target must trip the circuit breaker");
        assert!(reason.contains("src/ui/appView.ts"), "{reason}");
        assert!(reason.contains("3 consecutive review rounds"), "{reason}");
    }

    #[test]
    fn when_checking_review_history_given_distinct_findings_then_allows_progression() {
        let r1 = sample_review_report("f1", "boundary-matrix", "src/a.rs", "r1-1");
        let r2 = sample_review_report("f2", "boundary-matrix", "src/b.rs", "r2-1");
        let r3 = sample_review_report("f3", "boundary-matrix", "src/c.rs", "r3-1");

        assert!(review_circuit_breaker(&[r1, r2], &r3).is_none());
    }

    #[test]
    fn when_detecting_transition_gate_given_project_manifests_then_selects_matching_suite_command()
    {
        let root = scratch_dir("transition-gate-manifest");
        assert_eq!(transition_gate_command(&root), None);

        fs::write(root.join("package.json"), "{}").unwrap();
        assert_eq!(transition_gate_command(&root), Some("npm test"));

        fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        assert_eq!(transition_gate_command(&root), Some("cargo test"));

        let _ = fs::remove_dir_all(&root);
    }

    /// Core entry-point behavior: a full-suite transition failure still yields a
    /// repair ticket that validates and renders the canonical no-expectations
    /// section, because no source-code test expectation can be derived from a
    /// gate excerpt.
    #[test]
    fn when_creating_repair_ticket_given_full_suite_transition_failure_then_returns_valid_ticket_without_expectations()
     {
        let ticket = transition_fix_ticket(1, "cargo test", "assertion failed: left == right");
        assert!(
            ticket.test_expectations.is_empty(),
            "the repair ticket must carry no expectations: {:?}",
            ticket.test_expectations
        );

        let set = TicketSet {
            tickets: vec![ticket.clone()],
        };
        set.validate()
            .expect("the repair ticket must validate with an empty expectation vector");

        let rendered = ticket.to_markdown();
        assert!(
            rendered.contains("## Test Expectations\n\nNone."),
            "the repair ticket must render the canonical no-expectations section: {rendered}"
        );
    }

    /// Empty/zero boundary: the repair ticket carries an empty vector and the
    /// renderer turns it into exactly the canonical marker.
    #[test]
    fn when_creating_repair_ticket_given_full_suite_transition_failure_then_returns_empty_expectations()
     {
        let ticket = transition_fix_ticket(3, "cargo test", "boom");
        assert_eq!(ticket.test_expectations, Vec::<String>::new());

        let rendered = ticket.to_markdown();
        let section = rendered
            .split_once("## Test Expectations\n\n")
            .expect("the rendered ticket must carry the test-expectations section")
            .1
            .split_once("\n\n## Verification Gate")
            .expect("the test-expectations section must end before the gate")
            .0;
        assert_eq!(section, "None.");
    }

    /// Contract check: the empty expectation vector must not change any other
    /// field of the transition repair ticket.
    #[test]
    fn when_creating_repair_ticket_given_full_suite_transition_failure_then_preserves_existing_repair_contract()
     {
        let excerpt = "thread 'main' panicked: expected 1, got 2";
        let ticket = transition_fix_ticket(2, "cargo test", excerpt);

        assert_eq!(ticket.id, "g2-1-fix-full-test-suite");
        assert_eq!(ticket.blocked_by, Vec::<String>::new());
        assert_eq!(ticket.blocks, Vec::<String>::new());
        assert_eq!(ticket.title, "Fix full test suite regression (cargo test)");
        assert!(
            ticket.objective.contains("cargo test"),
            "{}",
            ticket.objective
        );
        assert_eq!(
            ticket.acceptance_criteria,
            vec!["The full test suite command `cargo test` exits with code 0.".to_string()]
        );
        assert!(ticket.prerequisites_assumed.contains("Queue round 2"));
        assert!(ticket.prerequisites_assumed.contains(excerpt));
        assert_eq!(
            ticket.out_of_scope,
            vec!["Unrelated features outside the specification.".to_string()]
        );
        assert_eq!(
            ticket.scope_of_changes,
            vec!["Resolve the cross-suite regression reported by `cargo test`.".to_string()]
        );
        assert_eq!(ticket.verification_gate, "cargo test");
    }

    /// Regression: the fabricated full-suite expectation must never return.
    #[test]
    fn when_creating_repair_ticket_given_full_suite_transition_failure_then_omits_synthetic_expectation()
     {
        let ticket = transition_fix_ticket(1, "cargo test", "failure");
        let synthetic = "when_running_full_test_suite_given_completed_queue_round_then_all_repository_tests_pass";
        assert!(
            !ticket
                .test_expectations
                .iter()
                .any(|entry| entry == synthetic),
            "the synthetic expectation must be gone: {:?}",
            ticket.test_expectations
        );
        assert!(
            !ticket.to_markdown().contains(synthetic),
            "the rendered repair ticket must not name the synthetic expectation"
        );
    }

    /// Edge-case table: empty and whitespace-only output collapses to the
    /// canonical no-output marker, while anything trimming to at most 1,200
    /// Unicode scalar values survives trimming byte for byte -- including a
    /// value at exactly the limit and multibyte text.
    #[test]
    fn when_transition_output_given_empty_or_within_limit_then_preserves_trimmed_contract() {
        let exact_limit = "a".repeat(1_200);
        let multibyte_at_limit = format!("{}é", "b".repeat(1_199));
        for (name, output, expected) in [
            ("empty", "", "command exited non-zero with no output"),
            (
                "whitespace only",
                " \n\t\n ",
                "command exited non-zero with no output",
            ),
            (
                "short",
                "  error: nothing to do  \n",
                "error: nothing to do",
            ),
            ("exact limit", exact_limit.as_str(), exact_limit.as_str()),
            (
                "multibyte at limit",
                multibyte_at_limit.as_str(),
                multibyte_at_limit.as_str(),
            ),
        ] {
            let excerpt = transition_failure_excerpt(output);
            assert_eq!(
                excerpt, expected,
                "{name}: the excerpt must be the trimmed text"
            );
            assert_eq!(
                excerpt.as_bytes(),
                expected.as_bytes(),
                "{name}: the trimmed text must survive byte for byte"
            );
            assert!(
                !excerpt.starts_with("...") && !excerpt.ends_with("..."),
                "{name}: within-limit output must carry no shortening marker: {excerpt}"
            );
        }
    }

    /// Core entry-point behavior: an oversized failing suite whose primary
    /// failure sits before a wall of passing-test logs reaches the real repair
    /// ticket through its existing prerequisite context, and the ticket contract
    /// stays untouched.
    #[test]
    fn when_transition_failure_given_oversized_diagnostics_then_repair_ticket_carries_selected_excerpt()
     {
        let mut output = String::new();
        output.push_str("test broken_arithmetic ... FAILED\n");
        output.push_str("---- broken_arithmetic stdout ----\n");
        output.push_str("thread 'broken_arithmetic' panicked at src/lib.rs:42:5:\n");
        output.push_str("assertion `left == right` failed\n");
        output.push('\n');
        for index in 0..80 {
            output.push_str(&format!(
                "[INFO] passing test {index} wrote a routine log line\n"
            ));
        }
        assert!(
            output.chars().count() > 1_200,
            "the fixture must be oversized"
        );

        let excerpt = transition_failure_excerpt(&output);
        let ticket = transition_fix_ticket(2, "cargo test", &excerpt);

        let expected = "test broken_arithmetic ... FAILED\n\
             ---- broken_arithmetic stdout ----\n\
             thread 'broken_arithmetic' panicked at src/lib.rs:42:5:\n\
             assertion `left == right` failed";
        assert_eq!(
            excerpt, expected,
            "the excerpt must be the extracted primary failure"
        );
        assert_eq!(
            ticket.prerequisites_assumed,
            format!("Queue round 2 completed, and `cargo test` failed with:\n{excerpt}"),
            "the repair ticket must carry the selected excerpt verbatim"
        );
        assert_eq!(ticket.id, "g2-1-fix-full-test-suite");
        assert_eq!(ticket.title, "Fix full test suite regression (cargo test)");
        assert!(
            ticket.objective.contains("cargo test"),
            "{}",
            ticket.objective
        );
        assert_eq!(
            ticket.acceptance_criteria,
            vec!["The full test suite command `cargo test` exits with code 0.".to_string()]
        );
        assert_eq!(ticket.blocked_by, Vec::<String>::new());
        assert_eq!(ticket.blocks, Vec::<String>::new());
        assert_eq!(
            ticket.out_of_scope,
            vec!["Unrelated features outside the specification.".to_string()]
        );
        assert_eq!(
            ticket.scope_of_changes,
            vec!["Resolve the cross-suite regression reported by `cargo test`.".to_string()]
        );
        assert_eq!(ticket.verification_gate, "cargo test");
        assert!(
            ticket.test_expectations.is_empty(),
            "the repair ticket must carry no expectations: {:?}",
            ticket.test_expectations
        );
        assert!(
            ticket
                .to_markdown()
                .contains("## Test Expectations\n\nNone."),
            "the repair ticket must still render the canonical no-expectations section"
        );
    }

    /// Contract: an oversized diagnostic selection is bounded to the first
    /// 1,200 Unicode scalar values of the extracted text, carries the shortening
    /// marker only when shortened, and lands on a character boundary.
    #[test]
    fn when_oversized_diagnostics_given_excerpt_exceeds_limit_then_truncates_combined_prefix_on_scalar_boundary()
     {
        // Each line stays under the extractor's per-line bound; together they
        // outgrow the excerpt cap, and the 1,200th scalar value is the
        // two-byte character so a byte-wise cut would split it.
        let first = format!("error[E0308]: {}", "a".repeat(498));
        let second = format!("error[E0277]: {}", "b".repeat(498));
        let third_prefix = format!("error[E0432]: {}é", "c".repeat(159));
        let third = format!("{third_prefix}{}", "d".repeat(50));
        let output = format!("{first}\n{second}\n{third}");
        assert!(
            output.chars().count() > 1_200,
            "the diagnostics must outgrow the excerpt cap"
        );

        let excerpt = transition_failure_excerpt(&output);

        let expected = format!("{first}\n{second}\n{third_prefix}...");
        assert_eq!(
            excerpt, expected,
            "the excerpt must be the bounded prefix of the diagnostics"
        );
        assert_eq!(
            excerpt.chars().count(),
            1_203,
            "the marker may add exactly three scalar values beyond the cap"
        );
        assert!(
            excerpt.ends_with("é..."),
            "the truncation must not split the multibyte character: {excerpt}"
        );
    }

    /// Edge-case table: oversized output with nothing the extractor recognizes
    /// still hands the repair ticket the final 1,200 Unicode scalar values of the
    /// full trimmed output behind the marker -- never splitting a character and
    /// never separately prepending a wrapper header.
    #[test]
    fn when_oversized_output_given_no_diagnostics_then_uses_utf8_safe_raw_tail() {
        // The tail begins with two-byte characters, so a byte-wise cut of the
        // last 1,200 bytes would split one and change the excerpt.
        let multibyte_tail = format!("{}{}", "é".repeat(600), "z".repeat(600));
        let unrecognized_logs =
            format!("{}{multibyte_tail}", "[INFO] server starting\n".repeat(20));

        // A harness warning is never a diagnostic, even when its text replays a
        // `[ERROR: ...]` wrapper, so these inputs have no extractable failure.
        let malformed_line = "[WARN] replayed wrapper [ERROR: exit code 1 for `npm test`]\n";
        let malformed_tail = format!("{}{}", "[INFO] step done\n".repeat(60), "x".repeat(180));
        let malformed_wrapper = format!("{malformed_line}{malformed_tail}");

        let non_leading_tail = format!("{}{}", "[INFO] tick\n".repeat(90), "y".repeat(120));
        let non_leading_wrapper = format!(
            "{}{malformed_line}{non_leading_tail}",
            "[INFO] launching runner\n".repeat(20)
        );

        // A recognized leading header with a plain body still takes the raw-tail
        // fallback, and the header is not re-attached on that path.
        let plain_tail = format!("{}{}", "[INFO] final step\n".repeat(60), "w".repeat(120));
        let plain_body = format!(
            "[ERROR: exit code 1 for `npm test`]\n{}{plain_tail}",
            "[INFO] runner step\n".repeat(40)
        );

        for (name, output, tail) in [
            ("unrecognized logs", unrecognized_logs, multibyte_tail),
            (
                "malformed wrapper-like line",
                malformed_wrapper,
                malformed_tail,
            ),
            (
                "non-leading wrapper-like line",
                non_leading_wrapper,
                non_leading_tail,
            ),
            ("plain body under a header", plain_body, plain_tail),
        ] {
            assert_eq!(
                tail.chars().count(),
                1_200,
                "{name}: the fixture tail must be the whole retained window"
            );
            assert!(
                output.chars().count() > 1_200,
                "{name}: the fixture must be oversized"
            );

            let excerpt = transition_failure_excerpt(&output);

            assert_eq!(
                excerpt,
                format!("...{tail}"),
                "{name}: the fallback is the final 1,200 scalar values behind the marker"
            );
            assert_eq!(
                excerpt.chars().count(),
                1_203,
                "{name}: the marker may add exactly three scalar values beyond the cap"
            );
            assert!(
                excerpt.starts_with("..."),
                "{name}: the raw-tail fallback is marked shortened"
            );
            assert!(
                !excerpt.contains("[WARN]") && !excerpt.contains("runner step"),
                "{name}: no banner or wrapper text is prepended on the fallback path: {excerpt}"
            );
        }
    }

    /// Contract: only a leading `[ERROR: ...]` verification header is restored,
    /// exactly once, and the startup banner under it stays out of the excerpt
    /// while the real failure is still extracted from the remaining output.
    #[test]
    fn when_verification_header_given_banner_and_diagnostics_then_prepends_header_without_banner() {
        let mut output = String::new();
        output.push_str("[ERROR: exit code 101 for `cargo test`]\n");
        output.push_str("   Compiling ejaj v0.1.0 (/tmp/ejaj)\n");
        output.push_str("    Finished `test` profile [unoptimized] target(s) in 12.3s\n");
        output.push_str("     Running unittests src/lib.rs\n");
        output.push_str("[INFO] startup banner: twelve providers registered\n");
        output.push('\n');
        output.push_str("test broken_arithmetic ... FAILED\n");
        output.push_str("---- broken_arithmetic stdout ----\n");
        output.push_str("thread 'broken_arithmetic' panicked at src/lib.rs:42:5:\n");
        output.push_str("assertion `left == right` failed\n");
        output.push('\n');
        for index in 0..80 {
            output.push_str(&format!(
                "[INFO] passing test {index} wrote a routine log line\n"
            ));
        }
        assert!(
            output.chars().count() > 1_200,
            "the fixture must be oversized"
        );

        let excerpt = transition_failure_excerpt(&output);

        let mut expected = String::new();
        expected.push_str("[ERROR: exit code 101 for `cargo test`]\n");
        expected.push_str("test broken_arithmetic ... FAILED\n");
        expected.push_str("---- broken_arithmetic stdout ----\n");
        expected.push_str("thread 'broken_arithmetic' panicked at src/lib.rs:42:5:\n");
        expected.push_str("assertion `left == right` failed");
        assert_eq!(
            excerpt, expected,
            "the header is restored once, ahead of the extracted failure only"
        );
        assert_eq!(
            excerpt
                .matches("[ERROR: exit code 101 for `cargo test`]")
                .count(),
            1,
            "the verification header must appear exactly once: {excerpt}"
        );
        for banner in [
            "Compiling ejaj",
            "Finished `test` profile",
            "Running unittests",
            "[INFO] startup banner",
        ] {
            assert!(
                !excerpt.contains(banner),
                "ordinary banner text must stay out of the diagnostics: {banner}"
            );
        }
    }

    /// Regression: the extractor's primary-before-secondary ordering keeps the
    /// real test and compiler failures ahead of unrelated trailing logs, so an
    /// excerpt that fits the cap never degenerates into the noisiest tail.
    #[test]
    fn when_trailing_logs_given_primary_failures_then_diagnostics_keep_primary_order() {
        let mut output = String::new();
        output.push_str("test broken_arithmetic ... FAILED\n");
        output.push_str("---- broken_arithmetic stdout ----\n");
        output.push_str("thread 'broken_arithmetic' panicked at src/lib.rs:42:5:\n");
        output.push_str("assertion `left == right` failed\n");
        output.push_str("  left: 1\n");
        output.push_str(" right: 2\n");
        output.push('\n');
        output.push_str("error[E0308]: mismatched types\n");
        output.push_str(" --> src/main.rs:7:9\n");
        output.push_str("  |\n");
        output.push_str("7 |     let total: u8 = 300;\n");
        output.push_str("  |         ^^^ expected `u8`, found integer\n");
        output.push('\n');
        output.push_str("[ERROR] secondary noise 0\n");
        output.push_str("[ERROR] secondary noise 1\n");
        for index in 0..80 {
            output.push_str(&format!("[INFO] routine progress line {index}\n"));
        }
        assert!(
            output.chars().count() > 1_200,
            "the fixture must be oversized"
        );

        let excerpt = transition_failure_excerpt(&output);

        let mut expected = String::new();
        expected.push_str("test broken_arithmetic ... FAILED\n");
        expected.push_str("---- broken_arithmetic stdout ----\n");
        expected.push_str("thread 'broken_arithmetic' panicked at src/lib.rs:42:5:\n");
        expected.push_str("assertion `left == right` failed\n");
        expected.push_str("  left: 1\n");
        expected.push_str(" right: 2\n");
        expected.push_str("error[E0308]: mismatched types\n");
        expected.push_str(" --> src/main.rs:7:9\n");
        expected.push_str("  |\n");
        expected.push_str("7 |     let total: u8 = 300;\n");
        expected.push_str("  |         ^^^ expected `u8`, found integer\n");
        expected.push_str("[ERROR] secondary noise 0\n");
        expected.push_str("[ERROR] secondary noise 1");
        assert_eq!(
            excerpt, expected,
            "primary failures keep their order ahead of the secondary logs"
        );
        assert!(
            !excerpt.ends_with("..."),
            "an excerpt that fits the cap carries no marker: {excerpt}"
        );
        assert!(
            !excerpt.contains("[INFO] routine progress line"),
            "routine progress lines are not diagnostics: {excerpt}"
        );
    }

    /// The queue-report parser keeps only valid, non-empty gate diagnostics from
    /// failed sections; absent or malformed blocks leave the id and ending, and
    /// a non-failed section never contributes output.
    #[test]
    fn when_retry_context_reads_queue_report_given_missing_malformed_or_nonfailed_diagnostics_then_failure_detail_remains_valid()
     {
        let valid = "# Ticket queue report\n\n2 tickets: 0 completed, 2 failed, 0 blocked.\n\n## 1-failed\n\n- Title: Failed\n- Status: failed\n- Ended: gate failed\n- Gate: `cargo check`\n- Gate output:\n```\nfinal diagnostic\n```\n\n## 2-other\n\n- Title: Other\n- Status: completed\n- Ended: declared\n- Gate: `true`\n- Gate output:\n```\nmust not leak\n```\n";
        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, valid);
        assert!(detail.contains("1-failed"), "{detail}");
        assert!(detail.contains("gate failed"), "{detail}");
        assert!(detail.contains("final diagnostic"), "{detail}");
        assert!(!detail.contains("must not leak"), "{detail}");
        assert!(!detail.contains("2-other"), "{detail}");

        for report in [
            "## 1-failed\n\n- Status: failed\n- Ended: gate failed\n",
            "## 1-failed\n\n- Status: failed\n- Ended: gate failed\n- Gate output:\nnot a fence\n",
            "## 1-failed\n\n- Status: failed\n- Ended: gate failed\n- Gate output:\n```\nunterminated\n",
            "## 1-failed\n\n- Status: failed\n- Ended: gate failed\n- Gate output:\n```\n```\n",
        ] {
            let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, report);
            assert!(detail.contains("1-failed"), "{detail}");
            assert!(detail.contains("gate failed"), "{detail}");
            assert!(
                !detail.contains("gate output:"),
                "no diagnostic is invented: {detail}"
            );
        }

        let long = "x".repeat(900);
        let report = format!(
            "## 1-failed\n\n- Status: failed\n- Ended: gate failed\n- Gate output:\n```\n{long}\n```\n"
        );
        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, &report);
        assert!(
            detail.contains(&long),
            "the parser retains the complete report excerpt before the plan cap"
        );
    }

    /// Regression: a heading-like line inside a valid fenced gate diagnostic is
    /// excerpt content, not the next ticket section, so the failed ticket keeps
    /// its non-empty excerpt.
    #[test]
    fn when_gate_output_contains_section_heading_given_valid_fenced_queue_report_then_retry_detail_preserves_excerpt()
     {
        let report = "# Ticket queue report\n\n2 tickets: 0 completed, 1 failed, 1 completed.\n\n## 1-heading\n\n- Title: Heading\n- Status: failed\n- Ended: gate failed\n- Gate: `cargo test`\n- Gate output:\n````\n## cargo test result\n```\nassertion failed: left == right\n```\n````\n\n## 2-after\n\n- Title: After\n- Status: completed\n- Ended: declared\n- Gate: `true`\n";

        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, report);

        assert!(detail.contains("1-heading"), "{detail}");
        assert!(detail.contains("gate failed"), "{detail}");
        assert!(
            detail.contains("## cargo test result"),
            "the heading stays in the excerpt: {detail}"
        );
        assert!(
            detail.contains("```\nassertion failed: left == right\n```"),
            "the backtick run stays content: {detail}"
        );
        assert!(
            !detail.contains("2-after"),
            "the later ticket does not leak: {detail}"
        );
    }

    /// Regression: a ticket-like heading followed by report-field-like lines
    /// inside a valid fenced gate diagnostic is excerpt content, not the next
    /// ticket section, so the failed ticket keeps the complete excerpt and the
    /// later genuine section stays out of it. An unterminated diagnostic still
    /// recovers at the next genuine section without inventing an excerpt.
    #[test]
    fn when_gate_output_contains_ticket_like_heading_given_valid_fenced_queue_report_then_excerpt_is_preserved()
     {
        let valid = "# Ticket queue report\n\n2 tickets: 0 completed, 1 failed, 1 completed.\n\n## 1-heading\n\n- Title: Heading\n- Status: failed\n- Ended: gate failed\n- Gate: `cargo test`\n- Gate output:\n````\n## 2-trap\n\n- Title: Trap\n- Status: failed\n- Ended: invented ending\n- Gate: `false`\n```\ninner run\n```\n````\n\n## 2-after\n\n- Title: After\n- Status: completed\n- Ended: declared\n- Gate: `true`\n";

        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, valid);

        assert_eq!(
            detail,
            "drained without completing every ticket (1-heading: gate failed; gate output: ## 2-trap\n\n- Title: Trap\n- Status: failed\n- Ended: invented ending\n- Gate: `false`\n```\ninner run\n```)"
        );

        let malformed = "# Ticket queue report\n\n2 tickets: 0 completed, 2 failed, 0 blocked.\n\n## 1-first\n\n- Title: First\n- Status: failed\n- Ended: gate failed\n- Gate: `cargo check`\n- Gate output:\n```\nunterminated diagnostic\n\n## 2-second\n\n- Title: Second\n- Status: failed\n- Ended: retry exhausted\n- Gate: `cargo test`\n- Gate output:\n```\nsecond diagnostic\n```\n";

        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, malformed);

        assert_eq!(
            detail,
            "drained without completing every ticket (1-first: gate failed; 2-second: retry exhausted; gate output: second diagnostic)"
        );
    }

    /// Regression: an unterminated diagnostic fence stops at the next ticket
    /// section header, so the malformed block stays confined to its own
    /// section and a later failed ticket still contributes its details.
    #[test]
    fn when_malformed_gate_fence_precedes_another_failure_given_incomplete_queue_report_then_all_failure_details_are_preserved()
     {
        let report = "# Ticket queue report\n\n2 tickets: 0 completed, 2 failed, 0 blocked.\n\n## 1-first\n\n- Title: First\n- Status: failed\n- Ended: gate failed\n- Gate: `cargo check`\n- Gate output:\n```\nunterminated diagnostic\n\n## 2-second\n\n- Title: Second\n- Status: failed\n- Ended: retry exhausted\n- Gate: `cargo test`\n- Gate output:\n```\nsecond diagnostic\n```\n";

        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, report);

        assert_eq!(
            detail,
            "drained without completing every ticket (1-first: gate failed; 2-second: retry exhausted; gate output: second diagnostic)"
        );
    }

    /// Regression: when an unterminated diagnostic fence is followed by another
    /// failed section whose valid fenced diagnostic starts with a Markdown
    /// heading (including a ticket-like heading and field lines), the second
    /// section's opening fence is not mistaken for the first section's close.
    #[test]
    fn when_malformed_gate_fence_precedes_heading_diagnostic_given_incomplete_queue_report_then_later_failure_detail_is_preserved()
     {
        let heading_start = "# Ticket queue report\n\n2 tickets: 0 completed, 2 failed, 0 blocked.\n\n## 1-first\n\n- Title: First\n- Status: failed\n- Ended: gate failed\n- Gate: `cargo check`\n- Gate output:\n```\nunterminated diagnostic\n\n## 2-second\n\n- Title: Second\n- Status: failed\n- Ended: retry exhausted\n- Gate: `cargo test`\n- Gate output:\n```\n## compiler output\nsecond diagnostic\n```\n";

        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, heading_start);

        assert_eq!(
            detail,
            "drained without completing every ticket (1-first: gate failed; 2-second: retry exhausted; gate output: ## compiler output\nsecond diagnostic)"
        );

        let ticket_like_start = "# Ticket queue report\n\n2 tickets: 0 completed, 2 failed, 0 blocked.\n\n## 1-first\n\n- Title: First\n- Status: failed\n- Ended: gate failed\n- Gate: `cargo check`\n- Gate output:\n```\nunterminated diagnostic\n\n## 2-second\n\n- Title: Second\n- Status: failed\n- Ended: retry exhausted\n- Gate: `cargo test`\n- Gate output:\n```\n## 3-trap\n\n- Title: Trap\n- Status: failed\nsecond diagnostic\n```\n";

        let detail = queue_retry_detail(&orchestrator::Outcome::Incomplete, ticket_like_start);

        assert_eq!(
            detail,
            "drained without completing every ticket (1-first: gate failed; 2-second: retry exhausted; gate output: ## 3-trap\n\n- Title: Trap\n- Status: failed\nsecond diagnostic)"
        );
    }

    /// Core entry-point behavior: one measured queue round over a single ready
    /// ticket attaches its whole-millisecond attribution to the result while
    /// reporting exactly the two existing elapsed lines -- the round total
    /// followed by its residual overhead, once each -- and leaving the result's
    /// outcome and report untouched.
    #[test]
    fn when_a_timed_queue_round_finishes_given_one_ready_ticket_then_returns_attributed_timing_and_preserves_elapsed_output()
     {
        let mut contributions = crate::timing::QueueContributions::new();
        contributions.record_model_attempt(Duration::from_millis(1_500));
        contributions.record_executed_tool(Duration::from_millis(250));
        contributions.record_verification_gate(Duration::from_millis(750));
        let elapsed = Duration::from_millis(3_000);
        // The result the round produced for its one ready ticket, with the
        // metrics still at their defaults because no attribution happened yet.
        let report = "# Ticket queue report\n\n1 ticket: 1 completed, 0 failed, 0 blocked.\n\n## 1-ready\n\n- Title: Ready ticket\n- Status: completed\n- Ended: gate accepted\n- Gate: `true`\n";
        let round = orchestrator::QueueResult {
            outcome: orchestrator::Outcome::Resolved,
            report: report.to_string(),
            metrics: orchestrator::QueueRoundMetrics::default(),
        };
        let mut out = OutputCoordinator::new(RecordingSink::default());

        let result = finish_timed_queue_round(&mut out, 1, &contributions, elapsed, round);

        assert_eq!(
            result.metrics.timing,
            crate::timing::QueueTimingBreakdown {
                total_elapsed_ms: 3_000,
                model_attempt_ms: 1_500,
                executed_tool_ms: 250,
                verification_gate_ms: 750,
                residual_overhead_ms: 500,
            },
            "the round's measured interval and contributors are attributed in whole milliseconds"
        );
        assert_eq!(
            out.sink().stdout,
            "[INFO] ticket-queue round 1 elapsed: 3.000 seconds\n[INFO] ticket-queue round 1 overhead elapsed: 0.500 seconds\n",
            "the existing total then overhead lines keep their labels, order and count"
        );
        assert!(
            matches!(result.outcome, orchestrator::Outcome::Resolved),
            "the round outcome is unchanged: {:?}",
            result.outcome
        );
        assert_eq!(result.report, report, "the round report is unchanged");
        assert!(
            result.metrics.tickets.is_empty(),
            "no ticket execution records are populated by this slice"
        );
    }
}

#[cfg(test)]
mod unattended_retry_tests {
    use super::retries_after_unattended_stop;
    use crate::loops::FailureKind;

    #[test]
    fn when_classifying_stop_given_each_failure_kind_then_only_eligible_kinds_retry() {
        assert!(retries_after_unattended_stop(None), "TurnEnd is eligible");
        for kind in [
            FailureKind::Malformed,
            FailureKind::StepLimit,
            FailureKind::ContextGuard,
        ] {
            assert!(
                retries_after_unattended_stop(Some(kind)),
                "{kind:?} is eligible"
            );
        }
        for kind in [FailureKind::Api, FailureKind::Transport] {
            assert!(
                !retries_after_unattended_stop(Some(kind)),
                "{kind:?} is not eligible"
            );
        }
    }
}
