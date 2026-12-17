# Proposal 34C: Synchronous Batch `tools.decide` and Guardrails in `execute_script` (`src/script.rs`)

## Problem

On large candidate sets (such as filtering dozens of `.ejaj/` session artifacts in `--diagnose` or ranking broad `tools.grep` / `tools.list` hits during repository reconnaissance), returning raw file contents exceeds QuickJS's `16 KiB` output cap (`OUTPUT_LIMIT_BYTES = 16_384`). `QuickJsEngine` needs an opt-in synchronous batch `tools.decide(states, questions)` binding with strict batch-size guardrails so scripts semantically filter/rank `8..=64` items in JavaScript and return only compact results.

---

## Guardrails for Existing `ejaj` Tests & Architecture

- **Strict anti-shoehorning guardrails in-sandbox (`src/script.rs`):**
  - **Hard runtime floor (`MIN_DECIDE_BATCH_ITEMS = 8`):** reject any `tools.decide` call with `states.len() < 8` immediately in-sandbox—before making any `DecisionRunner` call—throwing a descriptive JS `Error` instructing the model to inspect small candidate sets (`< 8` items) directly in JavaScript or via `tools.read` / `tools.grep`.
  - **Hard upper bounds:** enforce `states.len() <= MAX_DECIDE_BATCH_ITEMS` (`64`), `<= MAX_DECIDE_STATE_BYTES` (`32 * 1024` UTF-8 bytes) per serialized item, non-empty `questions`, and `<= MAX_DECIDE_CALLS_PER_SCRIPT` (`4`) invocations per `execute_script` run.
- **Zero drift when `decision_handle` is `None` (`src/script.rs:2111-2145`):**
  - Install `tools.decide` on `tools` **only** when `caps.decision_handle` is `Some`. Every existing `Capabilities::for_phase`, `read_only`, and `read_write` call defaults `decision_handle` to `None`, keeping `Object.keys(tools).sort()` identical (`["diff","grep","list","read"]` for read-only phases).
- **Pause QuickJS's `10s` CPU deadline only during host decision I/O (`src/script.rs:226-234`):**
  - Track host duration spent inside `DecisionHandle::decide_batch` in `Arc<AtomicU64>` (nanoseconds) and extend the QuickJS interrupt-handler deadline by that exact offset so pure-JS infinite loops still terminate at `DEFAULT_DEADLINE` (`10s`) while network calls rely on `Transport`'s HTTP timeout.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Extract small helpers for JS argument parsing and answer conversion (each `<= 15` cognitive complexity), name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. `decision_handle` on `Capabilities` (`src/script.rs`)

1. Add `pub decision_handle: Option<crate::llm::decisions::DecisionHandle>` to `Capabilities`:
   - Default to `None` in `Capabilities::for_phase`, `Capabilities::read_only`, and `Capabilities::read_write`.
   - Preserve `self.decision_handle` in `Capabilities::with_root` and `Capabilities::with_ejaj_records`.
   - Add `pub fn with_decisions(mut self, handle: Option<crate::llm::decisions::DecisionHandle>) -> Self`.

### 2. `tools.decide(states, questions)` Binding & Host-I/O Deadline Offset (`src/script.rs`)

1. In `QuickJsEngine::run`, create `host_io_nanos = Arc::new(AtomicU64::new(0))` and check `Instant::now() >= base_deadline + Duration::from_nanos(host_io_nanos.load(Ordering::Relaxed))` inside `set_interrupt_handler`.
2. In `install_tools`, when `let Some(handle) = caps.decision_handle.clone()`, install `tools.decide(states, questions)`:
   - Track per-script call count (`<= 4`).
   - Convert `states` (must be a JS array of `8..=64` JSON-serializable objects, each `<= 32 KiB` serialized).
   - Parse `questions` (non-empty JS object mapping `<questionId>` to `{ type: "bool", instructions, true_criteria, false_criteria }`, `{ type: "choice", instructions, choices: { <val>: <desc> } }`, or `{ type: "score", instructions, criteria: [<level>, ...] }`).
   - Measure `handle.decide_batch(&parsed_states, &parsed_questions)`, adding elapsed nanos to `host_io_nanos`.
   - Return a JS array aligned index-for-index with `states`: `{ ok: true, answers: { <id>: ... } }` on `Ok(resp)` or `{ ok: false, error }` on `Err(error)`.

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/script.rs` verifying:
  - `Object.keys(tools).sort()` omits `"decide"` when `decision_handle` is `None` and includes `"decide"` when `Some`.
  - `tools.decide` rejects `0`, `1`, and `7` items, `65` items, `> 32 KiB` items, malformed questions, and a 5th call in one script with zero `DecisionRunner` calls on validation failures.
  - Valid `8`-item batches return structured `bool` / `choice` / `score` answers and isolate single-item errors as `{ ok: false, error }`.
  - Pure-JS infinite loops still time out at `deadline` while simulated host delay inside `DecisionRunner` does not trip the JS CPU interrupt timer.
- Mark `T47` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/script.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib script && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
