# TODO

## Task DAG

```text
[T01]
```

## Status

| ID | Status | Depends On | Task |
| --- | --- | --- | --- |
| `T01` | `[ ]` | — | [Proposal 39: Run full Plan agent on `needs-info` triage stop to gather user input](#proposal-39-run-full-plan-agent-on-needs-info-triage-stop-to-gather-user-input) |

---

## Proposal 39: Run Full Plan Agent on `needs-info` Triage Stop to Gather User Input (`src/triage.rs`, `src/loops/plan.rs`, `src/loops/agent.rs`, `src/prompts/plan.rs`, `src/pipeline.rs`)

### Problem

When `Phase::Triage` (either on the initial triage pass or on the follow-up audit after a `ready-for-human` repair attempt) classifies one or more draft tickets as `needs-info`, `Pipeline::blocked_triage_retry` (`src/pipeline.rs:900-911`) currently drops back to `plan>> ` without running the Plan agent:

1. **Unfiltered `ticket-triage.md` dump buries the actual blocker (`src/pipeline.rs:906`):**
   - `blocked_triage_retry` prints the full `report.to_markdown(set)` to `stdout`, including every `ready-for-agent` and `done` ticket's audit notes and `### Agent Brief` blocks, followed by an internal-facing warning (`"...Deal with the blockers and call finish_plan again to start a new run."`). The user must scroll through hundreds of lines of already-passing tickets to find the single `- **Blocker explanation:**` that needs an answer.
2. **Zero `Phase::Plan` LLM turn before `plan>> ` (`src/pipeline.rs:1522-1532`, `src/loops/plan.rs:79-81, 123-140`, `src/main.rs:318-337`):**
   - `self.plan_agent.record_downstream_retry(plan, "triage", triage_blockers(report))` only overwrites `plan_agent.messages` in memory with `[system, assistant("<plan.md>\n[DOWNSTREAM RETRY]\nphase: triage\noutcome: ...")]` (capped at `MAX_RETRY_DETAIL_BYTES = 600`) and immediately returns `Step::Retry` to `rl.readline("plan>> ")`.
   - Unlike the initial Plan interview—where the Plan agent inspects the codebase, writes a 1–3 sentence summary of what needs user input, proposes concrete options (`A)`, `B)`, ...), and recommends one with a short justification (`### Q1 - ...` + `**Recommendation:**`)—the Plan agent never runs until *after* the user has already deciphered the raw triage report and typed a reply.

---

### Guardrails for Existing `ejaj` Tests & Contracts

- **Preserve full on-disk `ticket-triage.md` artifact (`src/pipeline.rs:848-854`):**
  - `<dir>/ticket-triage.md` continues to record the complete `report.to_markdown(set)` in draft-ticket order for every valid triage handoff.
- **Keep non-`needs-info` blocked triage paths deterministic (`src/pipeline.rs:397-413, 900-911, 1797-1808`):**
  - `repair_eligible` (`ready-for-human` with no `needs-info` or `wontfix`) keeps its one-shot `repair_and_audit` behavior.
  - Blocked reports containing **no** `TriageState::NeedsInfo` classification (for example `wontfix`-only reports, failed `ready-for-human` follow-up reports with no `needs-info`, and `triage::Outcome::TurnEnd` / `Failed` stops) keep the immediate `blocked_triage_retry` / `downstream_retry` return without an extra Plan-agent LLM request.
- **Preserve pinned `PLAN_SYSTEM_PROMPT` literals & section order (`tests/prompt_contract.rs:253-360`):**
  - Keep `OPENING_MARKER`, `PINNED_PLAN_FINDINGS_FACTS_BULLETS`, `RECOVERY_INSTRUCTIONS` inside `Downstream retry recovery.`, and the ordering `finding_facts_paragraph < recovery < not_prolonging` intact; add any new `needs-info` clarification guidance either by appending to the `Downstream retry recovery.` paragraph after the pinned sentences or via the post-triage kickoff message.
- **Update scripted `needs-info` pipeline tests intentionally (`tests/pipeline.rs`, `tests/hybrid_pipeline.rs`):**
  - Existing scripted `needs-info` tests (e.g. `triage_run(TriageScript::Blocked(TriageState::NeedsInfo))`, `blocked_run_transcript()`, `when_followup_triage_is_blocked_given_human_finding_then_retries_once_with_followup_blockers`, and `resume_after_blocked_triage`) currently script 4 provider calls (`plan`, `spec`, `tickets`, `triage`). Update their scripted transports to supply the post-triage `Phase::Plan` question-synthesis reply (routed to `giga` in `hybrid`/`giga` modes and `mid` in `mid` mode) and assert the rendered summary/question/recommendation output.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Keep every helper at cognitive complexity `<= 15`, name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

### Proposed Design

#### 1. Concise Blocked-Ticket Terminal Output on `needs-info` Stops (`src/triage.rs`, `src/pipeline.rs`)

- Add a focused rendering helper on `TriageReport` (for example `to_blocked_markdown(set: &TicketSet) -> String`) that renders only the non-authorizing ticket classifications (`!classification.state.authorizes_queue()`), keeping each blocked ticket's `## <id>: <title>`, `- **Category:**`, `- **State:**`, `- **Notes:**`, and `- **Blocker explanation:**` while omitting already-passing `ready-for-agent` and `done` sections from terminal `stdout`.
- When a triage stop (initial or post-repair) carries at least one `TriageState::NeedsInfo` classification:
  1. Log the filtered blocked-ticket markdown and a clear status notice explaining that triage stopped on `needs-info` (no tickets ran) and is returning to Plan mode to gather user input.
  2. Print `\n=== Plan agent ===\n` and enter the full Plan-agent clarification turn below.

#### 2. Automatic `Phase::Plan` Clarification Turn Before `plan>> ` (`src/loops/plan.rs`, `src/loops/agent.rs`, `src/prompts/plan.rs`, `src/pipeline.rs`)

- Seed `self.plan_agent` with `record_downstream_retry(plan, "triage", triage_blockers(report))` so the transcript starts from `[system, assistant("<plan.md>\n[DOWNSTREAM RETRY]\nphase: triage\noutcome: ...")]`.
- Build an untruncated `needs-info` clarification kickoff prompt carrying every `needs-info` (and any co-occurring non-ready) classification's `ticket_id`, `ticket_title`, `notes`, full `blocker_explanation`, and corresponding draft ticket fields (`objective`, `scope_of_changes`, `test_expectations`, `verification_gate`) so details exceeding `MAX_RETRY_DETAIL_BYTES` (`600` bytes) are preserved in full.
- Run a full `Phase::Plan` agent loop turn (`plan::Session` in `src/loops/plan.rs`, routed via `Phase::Plan` with full read-only `execute_script` capabilities `tools.list`, `tools.grep`, `tools.read`, `tools.diff`, and optional `tools.decide`) instructing the Plan agent to:
  1. Inspect the live repository read-only with `execute_script` if needed to verify the code/test facts behind each `needs-info` blocker;
  2. Present a brief 1–3 sentence summary of what needs user input, followed by `1–3` numbered questions in the standard Plan interview format (`### Q1 - <Question Title>`, `2–4` concrete options `A)`, `B)`, ..., and `**Recommendation:** <Option letter> — <Short rationale favoring simplicity>`);
  3. End its turn waiting for user input at `plan>> ` without calling `finish_plan`.
- **Guard against premature `finish_plan` during the `needs-info` question turn (`src/loops/agent.rs`, `src/loops/plan.rs`):**
  - Run this post-triage clarification turn in a user-input-required mode where any `finish_plan` tool call is rejected with a tool error directing the Plan agent to ask the user the clarifying question (with options and a recommendation) and end its turn, ensuring the model never silently answers a `needs-info` blocker on the user's behalf.
- **Live transcript continuity & failure fallback:**
  - When the clarification turn ends with `Outcome::TurnEnd`, leave the full clarification exchange (including `### Q1`, options, and recommendation) in `self.plan_agent`'s in-memory transcript and return `Step::Retry` to `plan>> `. When the user types `"A"` (or custom instructions) at `plan>> `, `pipeline.ask(input, &next_dir)` appends the user message directly to that conversation, allowing the Plan agent to fold the answer into the active plan (preserving all unaffected decisions, defaults, and constraints) and call `finish_plan`.
  - If the clarification turn fails (`Outcome::Failed(kind)`), log `[WARN]`, reset `self.plan_agent.record_downstream_retry(plan, "triage", triage_blockers(report))` so no partial failed turn remains in memory, and return `Step::Retry` to `plan>> `.

#### 3. Metrics & Trajectory Isolation (`src/pipeline.rs`, `src/loops/agent.rs`)

- `save_trajectory` (`src/loops/agent.rs:1505`) already skips persisting `plan.traj.json` when `phase == Phase::Plan && !matches!(stop, Stop::Handoff(_))`, leaving the triage-stopped run's `<dir>/trajectories/plan.traj.json` untouched.
- Persist `<dir>/metrics.json` (`terminal_outcome: "retry"`, `terminal_detail: "triage"`) with the completed handoff's `plan_interview` counters (`turns`, `elapsed_ms`), and carry the post-triage clarification turn's elapsed duration into `self.plan_elapsed` for the subsequent resumed run.

#### 4. Tests & Tracker Update

- Add caller-intent unit and integration tests across `src/triage.rs`, `src/loops/plan.rs`, `tests/pipeline.rs`, and `tests/hybrid_pipeline.rs` covering:
  - Filtered blocked-ticket markdown rendering (`needs-info` details shown, `ready-for-agent` / `done` Agent Briefs omitted from `stdout`, full `ticket-triage.md` preserved on disk).
  - Full `Phase::Plan` execution on initial and post-repair `needs-info` triage stops (including `execute_script` reconnaissance during the clarification turn, `giga` routing in `hybrid` mode, summary + `### Q1` + options + `**Recommendation:**` output, and rejection of premature `finish_plan` during that turn).
  - Seamless user reply on the very next `plan>> ` turn (`"A"`) producing a revised `finish_plan` handoff that preserves unaffected active-plan decisions and starts the new run.
  - Fallback to the clean `[DOWNSTREAM RETRY]` handover when the clarification turn hits a provider/step failure, and unchanged non-LLM `blocked_triage_retry` behavior for `wontfix`-only reports.
- Mark `T01` as `[x]` in `TODO.md`.

---

### Affected Files

- `src/triage.rs`
- `src/loops/agent.rs`
- `src/loops/plan.rs`
- `src/prompts/plan.rs`
- `src/pipeline.rs`
- `tests/pipeline.rs`
- `tests/hybrid_pipeline.rs`
- `tests/prompt_contract.rs`
- `TODO.md`

### Verification

```bash
cargo test --lib triage && cargo test --lib loops::plan && cargo test --test pipeline && cargo test --test hybrid_pipeline && cargo test --test prompt_contract && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
