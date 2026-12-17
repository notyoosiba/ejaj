# Proposal 20A: `Phase::Diagnose` Read-Only Tool Surface and Provider Routing (`src/tools.rs`, `src/config.rs`)

## Problem

Proposal 20 introduces an interactive, strictly read-only `ejaj --diagnose [path]` forensic mode, which requires an isolated `Phase::Diagnose` variant before wiring script discovery, digest rendering, or the CLI loop:

1. **Reusing `Phase::Plan` would advertise `finish_plan` (`src/tools.rs:332-454`):**
   - `--diagnose` must never hand off a plan, complete a ticket, or run `bash`; it must advertise `execute_script` only (like `Phase::Summary`) while reporting its own `"diagnose"` phase label.
2. **Provider routing covers only the 7 pipeline phases (`src/config.rs:207-328`):**
   - `Config::provider`, `Config::provider_role`, and `Config::provider_model` have exhaustive `match phase` blocks in `Mode::Hybrid` and need `Phase::Diagnose` routed identically to `Phase::Plan` (`mid` in `mid` mode; `giga` in `giga` and `hybrid` modes).

---

## Guardrails for Existing `ejaj` Tests & Clippy Policy

- **Do not alter behavior of the 7 existing pipeline phases (`src/tools.rs`, `src/config.rs`, `src/pipeline.rs`):**
  - Keep `Plan`, `Spec`, `Tickets`, `Triage`, `Code`, `Review`, and `Summary` labels, tool definitions, control-tool validation, and provider routing unchanged.
  - Keep `const ROUTE_PHASES: [Phase; 7]` in `src/metrics.rs` and `Pipeline` in `src/pipeline.rs` untouched.
- **Strictly read-only tool surface in `Phase::Diagnose` (`src/tools.rs`):**
  - `Tool::definitions(Phase::Diagnose)` must return `vec![execute_script]` only—no `bash`, no `finish_*`, and no `task_complete`.
  - `Tool::parse` must reject `"bash"`, all five `"finish_*"` handoff tools, and `"task_complete"` in `Phase::Diagnose`.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>`.
  - Avoid all `INTERNAL_IDENTIFIERS` (`provider_role`, `summarize`, `thinking_label`, `group_digits`, `call_time`, `measured`, etc.), and in `src/config.rs` never include `new` or `with_giga` in any `when_configuring_*` test title.
  - Do not add automated tests for `TODO.md` or markdown prose.

---

## Proposed Design

### 1. Add `Phase::Diagnose` and Read-Only Tool Surface (`src/tools.rs`)

1. Add `Diagnose` to `pub enum Phase` (`src/tools.rs:115-131`) with doc comments describing the read-only diagnostic session.
2. Map `Phase::Diagnose => "diagnose"` in `Phase::label` (`src/tools.rs:138-148`).
3. In `Tool::definitions` (`src/tools.rs:436-439`), return `vec![execute_script]` for `Phase::Diagnose` alongside `Phase::Summary`.
4. Verify `Capabilities::for_phase(Phase::Diagnose).writable` remains `false` (`matches!(phase, Phase::Code)` in `src/script.rs:61`), and `Tool::parse` (`src/tools.rs:475-551`) rejects `"bash"`, `"finish_plan"`, `"finish_spec"`, `"finish_tickets"`, `"finish_triage"`, `"finish_review"`, and `"task_complete"` when `phase == Phase::Diagnose`.

### 2. Route `Phase::Diagnose` Identically to `Phase::Plan` (`src/config.rs`)

1. Add `tools::Phase::Diagnose` alongside `tools::Phase::Plan` in:
   - `Config::provider` (`src/config.rs:209`),
   - `Config::active_provider_models` (`src/config.rs:230`),
   - `Config::provider_role` (`src/config.rs:286`), and
   - `Config::provider_model` (`src/config.rs:318`).
2. Confirm `Config::input_price`, `Config::cached_input_price`, and `Config::output_price` (`src/config.rs:340-380`) resolve `Phase::Diagnose` pricing through `self.provider_role(phase)` (`"mid"` in `Mode::Mid`; `"giga"` in `Mode::Giga` and `Mode::Hybrid`).

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/tools.rs` covering `Phase::Diagnose.label() == "diagnose"`, `Tool::definitions(Phase::Diagnose)` exposing only `execute_script`, and `Tool::parse` rejecting `bash`, every `finish_*` tool, and `task_complete` in `Phase::Diagnose`.
- Add caller-intent unit tests in `src/config.rs` verifying `Phase::Diagnose` routes to `mid` (`chat-completions`) in `Mode::Mid` and `giga` (`responses`) in `Mode::Giga` and `Mode::Hybrid`, including configured model and token pricing lookups.
- Mark `T39` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/tools.rs`
- `src/config.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib tools && cargo test --lib config && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
