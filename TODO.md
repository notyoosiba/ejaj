# TODO

## Task DAG

```text
[T01]
[T02] -> [T03] -> [T04] -> [T05] -> [T06]
```

## Status

| ID | Status | Depends On | Task |
| --- | --- | --- | --- |
| `T01` | `[x]` | — | [Proposal 39: Run full Plan agent on `needs-info` triage stop to gather user input](#proposal-39-run-full-plan-agent-on-needs-info-triage-stop-to-gather-user-input) |
| `T02` | `[x]` | — | Askable dirty step and abort |
| `T03` | `[x]` | `T02` | Preflight stash choice |
| `T04` | `[x]` | `T02` | Continue episode and disclosure |
| `T05` | `[x]` | `T03`, `T04` | Stash pop, dirty-handling metrics, and documentation |

---

## Proposal 39 progress

The self-change run of 2026-12-17 implemented this proposal, but the run
stopped at its verification gate: `tests/pipeline.rs` did not compile, the
gate exited 101, and the later work stayed unverified. A repair pass fixed
the gate failures. `cargo test`, `cargo clippy --all-targets -- -D warnings`,
and `cargo fmt --all --check` now pass.

### Done

- `src/triage.rs`: `to_blocked_markdown` renders only the non-authorizing
  classifications in draft-ticket order.
- `src/pipeline.rs`: `blocked_triage_retry` prints the concise blocked
  report on a `needs-info` stop, keeps the old output for every other
  blocked report, and carries a `TriageClarification` payload.
- `src/pipeline.rs`: `run_triage_clarification` runs the clarification turn
  strictly after `finalize_run` and carries `clarification_elapsed` into
  the resumed run.
- `src/prompts/plan.rs`: `clarification_kickoff` and
  `CLARIFICATION_KICKOFF_MARKER` render actionable blockers in full and
  list `wontfix` items as read-only context.
- `src/loops/agent.rs`: `PlanTurnMode::ClarificationRequired` rejects an
  unwarranted `finish_plan` and suspends a trailing handoff call.
- `src/loops/plan.rs`: `ask_clarification_in` returns `Asked`, `Unanswered`,
  or `Failed`.
- Tests: orchestration tests in `tests/pipeline.rs`, kickoff contract tests
  in `tests/prompt_contract.rs`, `ClarificationScript` in
  `tests/common/mod.rs`, and unit tests in `src/loops/agent.rs` and
  `src/loops/plan.rs`.
- Gate repairs: the missing `requests` binding in
  `when_clarification_asked_given_question_then_transcript_retained_without_rerun`,
  the character-boundary parity in the multibyte truncation test, the
  Unanswered warning wording, the `too_many_arguments` allow on
  `save_trajectory`, and two complexity-16 test functions split into helper
  functions.
- `tests/hybrid_pipeline.rs`: the `needs-info` hybrid mode test verifies the
  clarification turn routes to the giga provider.
- `tests/support/metrics_lifecycle_tests.rs`: the metrics lifecycle invariants
  verify the stopped run excludes clarification time and the resumed run keeps
  `plan_interview.elapsed_ms <= elapsed_ms`.

## Proposal 39: Run Full Plan Agent on `needs-info` Triage Stop to Gather User Input (`src/triage.rs`, `src/loops/plan.rs`, `src/loops/agent.rs`, `src/prompts/plan.rs`, `src/pipeline.rs`)

### Problem

When `Phase::Triage` (either on the initial triage pass or on the follow-up audit after a `ready-for-human` repair attempt) classifies one or more draft tickets as `needs-info`, `Pipeline::blocked_triage_retry` (`src/pipeline.rs:900-911`) currently drops back to `plan>> ` without running the Plan agent:

1. **Unfiltered `ticket-triage.md` dump buries the actual blocker (`src/pipeline.rs:906`):**
   - `blocked_triage_retry` prints the full `report.to_markdown(set)` to `stdout`, including every `ready-for-agent` and `done` ticket's audit notes and `### Agent Brief` blocks, followed by an internal-facing warning (`"...no answer is waited for. Deal with the blockers and call finish_plan again to start a new run."`). The user must scroll through hundreds of lines of already-passing tickets to find the single `- **Blocker explanation:**` that needs an answer.
2. **Zero `Phase::Plan` LLM turn before `plan>> ` (`src/pipeline.rs:1522-1532`, `src/loops/plan.rs:79-81, 123-140`, `src/main.rs:318-337`):**
   - `self.plan_agent.record_downstream_retry(plan, "triage", triage_blockers(report))` only overwrites `plan_agent.messages` in memory with `[system, assistant("<plan.md>\n[DOWNSTREAM RETRY]\nphase: triage\noutcome: ...")]` (capped at `MAX_RETRY_DETAIL_BYTES = 600`) and immediately returns `Step::Retry` to `rl.readline("plan>> ")`.
   - Unlike the initial Plan interview—where the Plan agent inspects the codebase, writes a 1–3 sentence summary of what needs user input, proposes concrete options (`A)`, `B)`, ...), and recommends one with a short justification (`### Q1 - ...` + `**Recommendation:**`)—the Plan agent never runs until *after* the user has already deciphered the raw triage report and typed a reply.

---

### Guardrails for Existing `ejaj` Tests & Contracts

- **Preserve full on-disk `ticket-triage.md` artifact (`src/pipeline.rs:848-854`):**
  - `<dir>/ticket-triage.md` continues to record the complete `report.to_markdown(set)` in draft-ticket order for every valid triage handoff.
- **Keep non-`needs-info` blocked triage paths deterministic (`src/pipeline.rs:397-413, 900-911, 977, 984, 1797-1808`):**
  - `repair_eligible` (`ready-for-human` with no `needs-info` or `wontfix`) keeps its one-shot `repair_and_audit` behavior.
  - Blocked reports containing **no** `TriageState::NeedsInfo` classification (for example `wontfix`-only reports, failed `ready-for-human` follow-up reports with no `needs-info`, `repair_pass` fallbacks at `src/pipeline.rs:977` and `:984`, and `triage::Outcome::TurnEnd` / `Failed` stops) keep the exact existing `report.to_markdown(set)` + `stderr_log("[WARN] ... no answer is waited for ...")` behavior and immediate `Step::Retry` return without an extra Plan-agent LLM request.
- **Preserve pinned `PLAN_SYSTEM_PROMPT` bytes (`tests/prompt_contract.rs:253-412`):**
  - Keep `PLAN_SYSTEM_PROMPT` unchanged—`tests/prompt_contract.rs:395-411` requires `RUN_ARTIFACT_PROHIBITIONS` to close the `Downstream retry recovery.` section immediately after `Call finish_plan immediately...` and before `Do not prolong the interview.`. Deliver all `needs-info`-specific clarification instructions via a dedicated post-triage kickoff message helper in `src/prompts/plan.rs`.
- **Minimize public/crate API churn (`src/loops/agent.rs:382-564`, `src/loops/plan.rs:88-117`):**
  - Keep existing `plan::Session::ask`, `plan::Session::ask_in`, and all five `run_agent_loop*` signatures unchanged so existing callers and unit tests do not require signature edits. Expose a dedicated `plan::Session::ask_clarification_in(...)` and thread an internal `PlanTurnMode` enum only through internal loop helpers.
- **Update scripted `needs-info` pipeline tests and `ScriptedTransport` intentionally (`tests/common/mod.rs`, `tests/pipeline.rs`, `tests/hybrid_pipeline.rs`, `tests/support/metrics_lifecycle_tests.rs`):**
  - Existing scripted `needs-info` tests across `tests/pipeline.rs` (including `triage_run(TriageScript::Blocked(TriageState::NeedsInfo))`, `blocked_run_transcript()`, `when_followup_triage_is_blocked_given_human_finding_then_retries_once_with_followup_blockers` with `FOLLOWUP_BLOCKED_CHILD`, `when_triaging_tickets_given_one_blocked_ticket_in_multiple_then_runs_no_partial_queue`, `when_triaging_tickets_given_each_non_authorizing_state_beside_done_and_ready_then_retries_without_execution`, `when_initial_triage_contains_human_blockers_given_needs_info_or_wontfix_then_retries_without_repair`, and `when_finishing_a_run_given_triage_or_summary_rejection_then_does_not_commit`) and `tests/support/metrics_lifecycle_tests.rs` (`767, 828, 900, 911`) currently assume `NeedsInfo` returns after 4 provider calls (`plan`, `spec`, `tickets`, `triage`) and assert `"no answer is waited for"` / the old `[WARN] Triage did not mark every draft ticket ready-for-agent` text.
  - Update `ScriptedTransport` (`tests/common/mod.rs:1804-1946`) with an explicit clarification script interface and marker-aware routing before `repeating_handoffs`, `plan_script`, and `plan_handoffs` (never whole-body substring matching across history, and handling both kickoff and `!waiting` continuation turns without trapping subsequent `pipeline.ask("A", ...)` turns or falling through to `step >= 3` `bash`/`task_complete`).
  - For the `HandoverTransport` 600-byte truncation tests in `tests/pipeline.rs:12617-13361` (`when_resuming_plan_given_long_downstream_outcome_then_preserves_both_ends_around_omission_marker`, `resume_after_blocked_triage`, `when_resuming_plan_given_collapsed_outcome_at_six_hundred_bytes_then_preserves_detail_without_marker`), introduce a separate `wontfix` helper (`wontfix_triage_arguments` / `wontfix_triage_source`) for those `handover_run` truncation tests so `blocked_triage_arguments`, `blocked_triage_source`, unit tests at `:13171-13368`, and `when_recovering_given_missing_blocker_detail_then_records_an_explicit_outcome` (`:13397`) keep testing direct 3-message `[DOWNSTREAM RETRY]` handover behavior unchanged, while new `handover_run` / `ScriptedTransport` tests verify the 5-message post-clarification transcript.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Keep every helper at cognitive complexity `<= 15`, name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

### Proposed Design

#### 1. Concise Blocked-Ticket Terminal Output on `needs-info` Stops (`src/triage.rs`, `src/pipeline.rs`)

- **Add `TriageReport::to_blocked_markdown(&self, tickets: &TicketSet) -> String` (`src/triage.rs`):**
  - Walks `tickets.tickets` in draft-ticket order and selects only classifications with `!classification.state.authorizes_queue()` (preserving the same `classification_markdown` formatting used by `to_markdown`, keeping `## <id>: <title>`, `- **Category:**`, `- **State:**`, `- **Notes:**`, and `- **Blocker explanation:**` while omitting `ready-for-agent` and `done` sections and `### Agent Brief` blocks).
  - If at least one classification is non-authorizing, returns `TRIAGE_TITLE` (`# Ticket triage report`) followed by `\n\n`, the selected blocks joined by `\n\n`, and a single trailing `\n`.
  - If every draft ticket authorizes the queue (empty blocked set), returns `String::new()`.
- **Update all four `blocked_triage_retry` call sites (`src/pipeline.rs:412, 942, 977, 984`):**
  - Thread `dir: &Path` / handle all four callers of `blocked_triage_retry` (`run_after_handoff` at `:412`, `repair_and_audit` at `:942`, and `repair_pass` at `:977` and `:984` where `dir` is already in scope).
  - Note that `repair_pass` (`:977`, `:984`) only executes on `repair_eligible` initial reports (which never contain `TriageState::NeedsInfo`), so clarification never triggers from those two call sites.
- **Differentiate terminal output by presence of `TriageState::NeedsInfo` (`src/pipeline.rs:900-911`):**
  - **When `report` contains at least one `TriageState::NeedsInfo` classification:**
    1. Print `report.to_blocked_markdown(set)` to `stdout` (instead of the full `report.to_markdown(set)`).
    2. Replace the old `"no answer is waited for. Deal with the blockers and call finish_plan again..."` warning with a clear `stderr` notice stating that triage stopped on `needs-info` (no subset of the draft set executed) and is returning to the Plan agent to gather user input.
    3. Seed `self.plan_agent.record_downstream_retry(plan, "triage", triage_blockers(report))`, set `self.run_terminal_detail = Some("triage".to_string())`, and return `Step::Retry` paired with an internal `TriageClarification` payload so `Pipeline::ask` runs the clarification turn *after* `finalize_run` (see Section 3).
  - **When `report` contains no `TriageState::NeedsInfo` classification:**
    - Preserve the exact existing `report.to_markdown(set)` `stdout` dump, exact existing `stderr` `[WARN]` wording (`"...no answer is waited for..."`), `downstream_retry`, and immediate `Step::Retry` without running the Plan agent.

#### 2. Automatic `Phase::Plan` Clarification Turn Before `plan>> ` (`src/loops/plan.rs`, `src/loops/agent.rs`, `src/prompts/plan.rs`, `src/pipeline.rs`)

- **Clarification kickoff prompt helper (`src/prompts/plan.rs`):**
  - Build a dedicated untruncated kickoff message helper carrying:
    - All `NeedsInfo` and `ReadyForHuman` classifications (`!classification.state.authorizes_queue()` excluding `Wontfix`) as actionable blockers, with `ticket_id`, `ticket_title`, `state`, `notes`, full untruncated `blocker_explanation`, and corresponding draft ticket fields (`objective`, `prerequisites_assumed`, `acceptance_criteria`, `scope_of_changes`, `test_expectations`, `verification_gate`) so details exceeding `MAX_RETRY_DETAIL_BYTES` (`600` bytes) are preserved in full.
    - Any co-occurring `Wontfix` classifications (when a mixed report also carries `NeedsInfo`) rendered only as brief read-only context (`ticket_id`, `ticket_title`, `wontfix`, `blocker_explanation`) explicitly marked as out-of-scope/non-question context so the Plan agent does not invent questions for `wontfix` items unless the user asks to revise scope.
    - `ReadyForAgent` and `Done` classifications are omitted completely.
    - Explicit instructions to:
      1. Inspect the live repository read-only with `execute_script` if needed to verify the code/test facts behind each blocker;
      2. Present a brief 1–3 sentence summary of what needs user input, followed by `1–3` numbered questions in the standard Plan interview format (`### Q1 - <Question Title>`, `2–4` concrete options `A)`, `B)`, ..., and `**Recommendation:** <Option letter> — <Short rationale favoring simplicity>`);
      3. End its turn waiting for user input at `plan>> ` without calling `finish_plan`.
  - Add a public/crate marker constant on the kickoff header so both tests (`tests/prompt_contract.rs`) and `ScriptedTransport` can identify clarification kickoffs reliably.
- **Dedicated `plan::Session::ask_clarification_in` and internal `PlanTurnMode` (`src/loops/plan.rs`, `src/loops/agent.rs`):**
  - Add `plan::Session::ask_clarification_in(&mut self, input: &str, invocation: InvocationContext<'_>) -> ClarificationOutcome`, returning:
    - `ClarificationOutcome::Asked` when the loop ended cleanly after asking the user a question (`waiting == true` / `telemetry.plan_turns_suspended_for_user_answers > 0`, or the newly appended assistant reply satisfies `asks_the_user` with non-empty text);
    - `ClarificationOutcome::Unanswered` when the loop stopped with `Stop::TurnEnd` without asking the user (for example, an empty reply, commentary-only text without `?` or `asks_the_user` markers after exhausting `MAX_COMMENTARY_CONTINUATIONS`, exhausted truncation recovery, or a defensive catch-all if `Stop::Handoff` ever arrived);
    - `ClarificationOutcome::Failed(FailureKind)` when the loop failed on a provider/step error.
  - Inside `src/loops/agent.rs`, introduce an internal `PlanTurnMode` (`Standard` vs `ClarificationRequired`) passed only to `run_agent_loop_in`, `run_agent_loop_capturing`, `run_agent_loop_inner`, `CallRunner`, `resolve_tool_free_turn`, and `premature_turn_continuation_instruction`:
    - In `CallRunner::parsed` (`src/loops/agent.rs:791-800`), when `phase == Phase::Plan` and `Tool::FinishPlan`:
      - If `waiting` is `true`, existing `self.handoff(...)` already suspends cleanly via `CallOutcome::Suspend` and drops trailing tool calls.
      - If `waiting` is `false` and mode is `ClarificationRequired`, reject `finish_plan` through `self.reject(call, ...)` returning `ParsedCall::Run { display, result, elapsed }` with a tool error directing the Plan agent to ask the user its clarifying question (with options and a recommendation) and end its turn rather than answering on the user's behalf.
    - In `resolve_tool_free_turn` (`src/loops/agent.rs:1460-1474`), `waiting == true` already returns before `is_premature_commentary_turn`. When `!waiting` and mode is `ClarificationRequired`, `premature_turn_continuation_instruction(Phase::Plan, mode)` omits the `"call finish_plan now"` branch and instructs the model to ask its clarifying question explicitly and wait.
- **Live transcript continuity & fallback (`src/pipeline.rs`):**
  - Before calling `ask_clarification_in`, `self.plan_agent` holds `[system, assistant("<plan.md>\n[DOWNSTREAM RETRY]\nphase: triage\noutcome: ...")]`.
  - When `ask_clarification_in` returns `ClarificationOutcome::Asked`:
    - Leave the full clarification exchange (`[system, assistant(plan + [DOWNSTREAM RETRY]), user(kickoff), assistant(question)]`) in `self.plan_agent`'s in-memory transcript and return `Step::Retry` to `plan>> `.
    - When the user types `"A"` (or custom instructions) at `plan>> `, `pipeline.ask(input, &next_dir)` appends `Message::user(input)` directly after the clarifying question. Note that the immediate prior assistant message is now the clarifying question rather than `[DOWNSTREAM RETRY]` (`src/prompts/plan.rs:49`, same as any multi-turn Plan interview after a downstream retry); `messages[1]` still retains the canonical plan and `[DOWNSTREAM RETRY]` marker in context so the Plan agent folds the user's answer into the active plan, preserves unaffected decisions/defaults/constraints, and calls `finish_plan`.
  - When `ask_clarification_in` returns `ClarificationOutcome::Unanswered` or `ClarificationOutcome::Failed(kind)`:
    - Log `[WARN]` naming the reason (`kind.label()` or that no clarifying question was produced), reset `self.plan_agent.record_downstream_retry(plan, "triage", triage_blockers(report))` so no partial/empty/commentary turn pollutes memory, leave `self.run_started = None` and `self.plan_elapsed = Duration::ZERO`, and return `Step::Retry` to `plan>> `.

#### 3. Metrics & Trajectory Isolation (`src/pipeline.rs`, `src/loops/agent.rs`)

- **Chosen execution order around `finalize_run` (`src/pipeline.rs:334-335, 465-508`):**
  - Run the post-triage clarification turn **strictly after** `self.finalize_run(dir, step)` in `Pipeline::ask` (by having `run_after_handoff` return `(Step, Option<TriageClarification>)`), never inside `run_after_handoff` before `finalize_run`.
  - This guarantees one non-overlapping timing model:
    1. `finalize_run` records the stopped run's `<dir>/metrics.json` (`terminal_outcome: "retry"`, `terminal_detail: "triage"`, `elapsed_ms` covering only `run_started..finalize_run`, and `plan_interview` covering only the completed handoff's `turns` and `elapsed_ms`) and resets `self.run_started = None`, `self.plan_elapsed = Duration::ZERO`, and `self.plan_turns = 0`.
    2. `Pipeline::ask` then prints `\n=== Plan agent ===\n` and executes `run_triage_clarification` starting at `clarification_started = self.clock.now()`.
    3. Only if `ClarificationOutcome::Asked` succeeds: set `self.run_started = Some(clarification_started)` and `self.plan_elapsed = clarification_elapsed` (without incrementing `self.plan_turns` for the synthetic kickoff), so the *resumed* run's `plan_interview.elapsed_ms` includes `clarification_elapsed` and satisfies `plan_interview.elapsed_ms <= metrics.elapsed_ms` with zero overlap against the stopped run.
- **Trajectory and token accounting (`src/loops/agent.rs:1505`, `src/pipeline.rs:492`):**
  - `save_trajectory` (`src/loops/agent.rs:1505`) continues to skip persisting `plan.traj.json` for `Phase::Plan` stops other than `Stop::Handoff(_)`, so the stopped run's `<dir>/trajectories/plan.traj.json` is never overwritten or corrupted.
  - Because `collect_trajectory_usage` (`src/pipeline.rs:492`) aggregates only persisted `*.traj.json` snapshots (and each `run_agent_loop_capturing` call records telemetry only for that invocation), clarification provider token counts and HTTP request counts remain excluded from both the stopped run's and the resumed run's `provider_roles` metrics; only `clarification_elapsed` and the `run_started` anchor carry forward into the resumed run.

#### 4. Tests & Tracker Update

- **`tests/prompt_contract.rs`:**
  - Verify `PLAN_SYSTEM_PROMPT` remains byte-identical (`RUN_ARTIFACT_PROHIBITIONS` / `PINNED_PLAN_FINDINGS_FACTS_BULLETS`).
  - Add contract tests for the new clarification kickoff helper: untruncated long `blocker_explanation` (`> 600` bytes), `notes`, draft ticket fields, `### Q1` / options / `**Recommendation:**` formatting instructions, `Wontfix` non-question context handling, and exclusion of `ReadyForAgent` / `Done` tickets.
- **`tests/common/mod.rs`:**
  - Add `ClarificationScript` and builder methods on `ScriptedTransport` supporting: clarifying question, `execute_script` reconnaissance before the question, premature `finish_plan` rejection (`!waiting`), commentary-only `!waiting` continuation, `TurnEnd` without a question, and `ApiError`.
  - Match clarification turns before `repeating_handoffs`, `plan_script`, and `plan_handoffs` using active clarification turn state / kickoff+continuation message detection (never whole-body history matching) so follow-up `pipeline.ask("A", ...)` turns route normally.
- **Unit and integration tests (`src/triage.rs`, `src/loops/agent.rs`, `src/loops/plan.rs`, `tests/pipeline.rs`, `tests/hybrid_pipeline.rs`, `tests/support/metrics_lifecycle_tests.rs`):**
  - `to_blocked_markdown`: draft-ticket order, single trailing newline, non-authorizing filtering (`ReadyForAgent` / `Done` omitted), empty string when all tickets authorize queue, and full `ticket-triage.md` artifact preserved on disk.
  - Full `Phase::Plan` clarification execution on initial and post-repair `needs-info` triage stops (including `execute_script` reconnaissance, premature `finish_plan` rejection when `!waiting`, `!waiting` commentary continuation wording omitting `finish_plan`, and new `NeedsInfo` `hybrid` mode test in `tests/hybrid_pipeline.rs` verifying `giga` routing).
  - Clarification outcome boundaries: non-question `TurnEnd` fallback, `Failed` fallback, and unchanged non-LLM `blocked_triage_retry` behavior and `"no answer is waited for"` stderr warning for `wontfix`-only reports.
  - End-to-end user reply on the next `plan>> ` turn (`"A"`): verify 5-message transcript `[system, assistant(plan + [DOWNSTREAM RETRY]), user(kickoff), assistant(question), user("A")]`, resumed `finish_plan` handoff preserving unaffected active-plan decisions, and metrics invariants (`metrics.json` in `metrics_lifecycle_tests.rs` excluding clarification time from the stopped run and preserving `plan_interview.elapsed_ms <= elapsed_ms` on the resumed run).
  - Long-field boundary test: verify blocker explanations and draft ticket fields exceeding `600` bytes reach the clarification request untruncated.
  - Switch the three `HandoverTransport` 600-byte handover truncation tests in `tests/pipeline.rs:12617-13115` to `wontfix_triage_arguments` / `wontfix_triage_source`, leaving `blocked_triage_arguments`, `blocked_triage_source`, and `when_recovering_given_missing_blocker_detail_then_records_an_explicit_outcome` intact.
- **Tracker:**
  - Mark `T01` as `[x]` in `TODO.md` once implementation and verification pass.

---

### Affected Files

- `src/triage.rs`
- `src/loops/agent.rs`
- `src/loops/plan.rs`
- `src/prompts/plan.rs`
- `src/pipeline.rs`
- `tests/common/mod.rs`
- `tests/pipeline.rs`
- `tests/hybrid_pipeline.rs`
- `tests/support/metrics_lifecycle_tests.rs`
- `tests/prompt_contract.rs`
- `TODO.md`

### Verification

```bash
cargo test && cargo clippy --all-targets -- -D warnings
```
