# Proposal 34D: Agent-Loop `DecisionHandle` Dispatch and Dynamic `jeff` Guidance (`src/tools.rs`, `src/prompts/mod.rs`, `src/loops/`)

## Problem

With `Config::decision_handle()` (`src/config.rs`) and `Capabilities::with_decisions` (`src/script.rs`) in place, `execute_script` dispatches from `src/loops/agent.rs` still construct `Capabilities` without `Config`'s `DecisionHandle`, and agent sessions have no runtime guidance explaining when—and when **not**—to call `tools.decide`.

---

## Guardrails for Existing `ejaj` Tests & Prompt Contracts

- **Never edit static `*_SYSTEM_PROMPT` constants (`tests/prompt_contract.rs`, `src/prompts/review.rs`):**
  - Leave `PLAN_SYSTEM_PROMPT`, `SPEC_SYSTEM_PROMPT`, `TICKETS_SYSTEM_PROMPT`, `TRIAGE_SYSTEM_PROMPT`, `REVIEW_SYSTEM_PROMPT`, `CODE_SYSTEM_PROMPT`, `SUMMARY_SYSTEM_PROMPT`, and `DIAGNOSE_SYSTEM_PROMPT` byte-for-byte untouched, and avoid all forbidden prompt phrases (such as `"numeric limit"`).
  - Append `prompts::jeff_script_guidance(config.has_jeff(), phase)` dynamically alongside `scope` at session startup so transcripts are 100% unchanged whenever `!config.has_jeff()`.
- **Keep `Phase::Summary` free of `tools.decide`:**
  - Never pass a `DecisionHandle` or `jeff_script_guidance` in `Phase::Summary` (nor inject guidance in `Phase::Tickets`).
- **Keep existing `Tool::run_with_context_in` and `Tool::run_with_context` signatures intact (`src/tools.rs`):**
  - Add `Tool::run_with_decisions_in` (taking `Option<&Path>` root, `Phase`, `ToolContext`, `Option<&Path>` session_dir, and `Option<DecisionHandle>`) while keeping `run_with_context_in` and `run_with_context` delegating with `None`.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. Thread `DecisionHandle` Through `agent.rs` into `Tool` (`src/tools.rs`, `src/loops/agent.rs`)

1. In `src/tools.rs`, add `pub(crate) fn run_with_decisions_in(&self, root: Option<&Path>, phase: Phase, context: ToolContext, session_dir: Option<&Path>, decisions: Option<crate::llm::decisions::DecisionHandle>) -> Result<String, String>`:
   - For `Tool::ExecuteScript(args)`, build `Capabilities::for_phase(phase)` (applying `.with_root(root)` when `Some(root)`) and `.with_decisions(if phase == Phase::Summary { None } else { decisions })`, then run `QuickJsEngine::new().run(&args.code, &caps)`.
2. In `src/loops/agent.rs`, store `decision_handle: if phase == Phase::Summary { None } else { config.decision_handle() }` on `CallRunner` and invoke `tool.run_with_decisions_in(self.invocation.root, self.phase, context, session_dir, self.decision_handle.clone())` in `CallRunner::run_command`.

### 2. Dynamic `jeff_script_guidance` Across Active Loops (`src/prompts/mod.rs`, `src/loops/`)

1. Add `pub fn jeff_script_guidance(enabled: bool, phase: crate::tools::Phase) -> &'static str` in `src/prompts/mod.rs`:
   - Returns `""` when `!enabled` or `matches!(phase, Phase::Tickets | Phase::Summary)`.
   - Otherwise returns concise guidance documenting `tools.decide(states, questions)` and enforcing: **never** use `tools.decide` for exact symbol/text searches (`tools.grep` / `tools.list`) or small candidate sets (fewer than 8 items—inspect those directly); **do** use `tools.decide` inside `execute_script` when an exploratory search or `.ejaj/**` scan yields 8 to 64 candidates that benefit from semantic filtering or ranking in JavaScript before returning a compact result.
2. Append `prompts::jeff_script_guidance(config.has_jeff(), Phase::...)` to `Message::system(...)` in:
   - `src/loops/plan.rs` (`Session::new`, `Phase::Plan`),
   - `src/loops/spec.rs` (`to_spec_in`, `Phase::Spec`),
   - `src/loops/triage.rs` (`audit_in`, `Phase::Triage`),
   - `src/loops/review.rs` (`audit_in`, `Phase::Review`),
   - `src/loops/code.rs` (`Session::run_ticket_attempt`, `Phase::Code`), and
   - `src/loops/diagnose.rs` (`Session`, `Phase::Diagnose`).

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests verifying:
  - `jeff_script_guidance` returns `""` when disabled or in `Tickets`/`Summary`, and returns guidance without forbidden prompt phrases when enabled in `Plan`, `Spec`, `Triage`, `Review`, `Code`, and `Diagnose`.
  - `run_agent_loop` with `Config::with_jeff(...)` exposes `tools.decide` inside `execute_script` for non-`Summary` phases and keeps `tools.decide` absent in `Phase::Summary` and when `!config.has_jeff()`.
- Mark `T48` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/tools.rs`
- `src/prompts/mod.rs`
- `src/loops/agent.rs`
- `src/loops/plan.rs`
- `src/loops/spec.rs`
- `src/loops/triage.rs`
- `src/loops/review.rs`
- `src/loops/code.rs`
- `src/loops/diagnose.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib tools && cargo test --lib prompts && cargo test --lib loops && cargo test --test prompt_contract && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
