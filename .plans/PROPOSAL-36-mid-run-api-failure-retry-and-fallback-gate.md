# Proposal 36: Mid-Run API/Transport Failure Recovery, Proxy Timeout Retries & Fallback Gate (`src/retry.rs`, `src/loops/agent.rs`, `src/orchestrator.rs`)

## Problem

When a long `Phase::Code` attempt experiences a provider or reverse-proxy error late in a ticket (for example, failing on step 93 with `"exit_status": "API error"`, `transient_retries: 0`, `retry_role: null`, `verification_gate_count: 0` after 92 successful tool steps already made the ticket's verification gate green on disk), three gaps compound to abort the run and discard passing work:

1. **Missing reverse-proxy timeout statuses and opaque failure trajectories (`src/retry.rs:180`, `src/loops/agent.rs:294-322`):**
   - `retry::should_retry` treats `408 | 500 | 502 | 503 | 504 | 529` as transient, omitting reverse-proxy / Cloudflare origin timeouts (`499 | 520..=524`) common on long reasoning turns, so a single `524` aborts immediately with `transient_retries == 0`.
   - `TrajectorySnapshot` (`src/loops/agent.rs:294-306`) persists `exit_status: "API error"` without the `CallError` status or message, hiding which HTTP status or decode error terminated the attempt.
2. **No handover retry or `mid -> giga` escalation after mid-run progress (`src/orchestrator.rs:948-950, 1043-1061`):**
   - `retries_after_first_stop` returns `matches!(kind, FailureKind::StepLimit | FailureKind::ContextGuard)`. Even when Attempt 1 executed dozens of tool calls (and even in `hybrid` mode where Attempt 2 escalates to `giga` on a separate provider), a mid-run `FailureKind::Api | FailureKind::Transport | FailureKind::Malformed` never reaches `retry_once`.
3. **Asymmetric verification gate on terminal failure (`src/orchestrator.rs:1060` vs. `1097`):**
   - After Attempt 2, `retry_once` (`src/orchestrator.rs:1097-1101`) runs `invoke_gate` unconditionally—even when Attempt 2 ended in `Failed(FailureKind::Api)`—and resolves `Ok(()) => Ending::GateAccepted`.
   - On Attempt 1, an unretried `Failed(_)` returns `Ending::AgentFailure(kind)` without ever checking `invoke_gate`.

---

## Guardrails for Existing `ejaj` Tests & Contracts

- **Preserve Turn-1 / zero-progress fatal behavior byte-for-byte (`src/orchestrator.rs:2768-2786`, `tests/hybrid_pipeline.rs:1252-1350`, `tests/support/retry_tests.rs:810-874`):**
  - Existing contracts explicitly assert that when Attempt 1 fails **before executing any tool call** (`bash_calls == 0 && execute_script_calls == 0`—such as HTTP `401`, HTTP `403`, 3x Turn-1 transport exhaustion, or Turn-1 malformed response, even against a scripted `exit 0` gate), **neither `retry_once` nor `invoke_gate` runs** (`attempt_count == 1`, `verification_gate_count == 0`, `diff_calls == 0`, `Ending::AgentFailure(kind)`).
  - Gate mid-run handover retry strictly on **executed tool progress** (`first.telemetry.bash_calls > 0 || first.telemetry.execute_script_calls > 0`) AND exclude permanent HTTP `401` / `403` / permanent-quota errors if they ever occur mid-run.
- **Keep `TrajectorySnapshot` backward-compatible for non-failure stops (`src/loops/agent.rs:294-306`, `src/metrics.rs`):**
  - Serialize `#[serde(skip_serializing_if = "Option::is_none")] exit_detail: Option<&'a str>` only when `Stop::Failed(_)` carries a diagnostic string, leaving successful/turn-end trajectory JSON schemas untouched and keeping `metrics.rs` deserialization compatible.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Extract small predicate helpers in `src/retry.rs` and `src/orchestrator.rs` so every function stays `<= 15` cognitive complexity, and use `when_<action>_given_<context>_then_<outcome>` test names without banned `INTERNAL_IDENTIFIERS`.

---

## Proposed Design

### 1. Transient Proxy Timeouts & Failure `exit_detail` (`src/retry.rs`, `src/loops/agent.rs`)

1. In `src/retry.rs:180`, expand transient HTTP status codes from `408 | 500 | 502 | 503 | 504 | 529` to `408 | 499 | 500 | 502 | 503 | 504 | 520..=524 | 529` (updating `RETRYABLE_API_STATUSES` tests while keeping `400`, `401`, `403`, `404`, `422` non-retryable).
2. In `src/loops/agent.rs`, capture `exit_detail: Option<String>` alongside `Stop::Failed(kind)` (formatted from `CallError` or context-guard detail) and write `#[serde(skip_serializing_if = "Option::is_none")] exit_detail: Option<&'a str>` into `TrajectorySnapshot`; also expose `permanent_failure: bool` on `AgentRun` / `code::Attempt` when `CallError::Api { status: 401 | 403, .. }` or `retry::is_permanent_quota_error` triggered the stop.

### 2. Mid-Run Progress Handover Retry & Authoritative Final Gate (`src/orchestrator.rs`)

1. Add a pure helper `fn retries_after_first_attempt(kind: FailureKind, attempt: &code::Attempt) -> bool` in `src/orchestrator.rs`:
   - Returns `true` unconditionally for `FailureKind::StepLimit | FailureKind::ContextGuard` (existing behavior).
   - Returns `true` for `FailureKind::Api | FailureKind::Transport | FailureKind::Malformed` **when and only when** `!attempt.permanent_failure && (attempt.telemetry.bash_calls > 0 || attempt.telemetry.execute_script_calls > 0)`.
2. Because `retry_once` (`src/orchestrator.rs:1071-1112`) builds the `[RETRY HANDOVER]` with `work_tree_diff()`, escalates `mid -> giga` in `hybrid` mode, and **always runs `invoke_gate` afterward** (`Ok(()) => Ending::Declared` or `Ending::GateAccepted`), routing mid-run `Failed(_)` attempts through `retry_once` recovers both:
   - tickets that had 1–2 steps remaining when `mid` dropped (completed cleanly by `giga` / Attempt 2), and
   - tickets whose gate was already green on disk even if Attempt 2 also fails (`Ending::GateAccepted`).
3. If a mid-run `permanent_failure` (`401`/`403`/quota exhaustion after `bash_calls + execute_script_calls > 0`) skips `retry_once`, run `invoke_gate` once before returning `Ending::AgentFailure(kind)` so already-completed work on disk still resolves as `Ending::GateAccepted` when the gate exits `0`.

### 3. Unit & Integration Test Coverage

- `src/retry.rs`: boundary tests for `499` and `520..=524` retrying with backoff vs. `400`/`401`/`403`/`404`/`525` failing immediately.
- `src/loops/agent.rs`: trajectory test confirming `exit_detail` records the status and message on `Stop::Failed(FailureKind::Api)` and is omitted on `Stop::Complete` / `Stop::TurnEnd`.
- `src/orchestrator.rs` & `tests/hybrid_pipeline.rs`:
  - Mid-run `FailureKind::Api` after `>= 1` executed tool call escalates `mid -> giga` with `[RETRY HANDOVER]` and resolves as `Declared` (when Attempt 2 calls `task_complete`) or `GateAccepted` (even when Attempt 2 also fails, if the verification gate exits `0`).
  - Existing Turn-1 `401`, `403`, `Transport`, and `Malformed` tests (`bash_calls == 0 && execute_script_calls == 0`) continue to skip both retry and gate.
- Mark `T51` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/retry.rs`
- `src/loops/agent.rs`
- `src/loops/code.rs`
- `src/orchestrator.rs`
- `tests/hybrid_pipeline.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib retry && cargo test --lib loops::agent && cargo test --lib orchestrator && cargo test --test hybrid_pipeline && cargo test --test pipeline -- retry && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
