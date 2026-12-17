# Proposal 34E: Optional `Jeff` Semantic Corpus Pre-Triage in `ejaj --diagnose` (`src/metrics.rs`, `src/main.rs`)

## Problem

Deterministic `RunMetrics` counters in `render_diagnostic_digest` (`src/metrics.rs`) treat every `TerminalOutcome::Complete` run with `0` tool errors as healthy—missing silent `[DOWNSTREAM RETRY]` scope drops—and expand only the newest session plus the single newest incomplete session. When `Config::has_jeff()` is `true` and a corpus holds `>= 8` sessions, `ejaj --diagnose` can classify compact per-session summaries in parallel via `DecisionHandle` to surface false-green runs and expand cluster-diverse high-value exemplars.

---

## Guardrails for Existing `ejaj` Tests & Architecture

- **Same `>= 8` batch floor and zero drift without `Jeff` (`src/metrics.rs`):**
  - Whenever `!config.has_jeff()`, `target` is `DiagnoseTarget::Session(_)`, or `DiagnoseTarget::Corpus` has `< MIN_DECIDE_BATCH_ITEMS` (`8`) child session directories, `render_enriched_diagnostic_digest` must return `render_diagnostic_digest(target)` directly with **zero** `DecisionHandle` calls.
  - Keep `render_diagnostic_digest`, `render_session_digest`, `render_corpus_report`, and `METRICS_SCHEMA_VERSION` unchanged.
- **Graceful fallback on classifier failure:**
  - If all `Jeff` batch items fail (for example on HTTP `504` or transport errors), emit a `[WARN]` line via `status::shared().stderr_log` and return `render_diagnostic_digest(target)` rather than aborting `ejaj --diagnose`.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Extract small helpers for compact session-state construction, question building, and Markdown rendering (each `<= 15` cognitive complexity).
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. `render_enriched_diagnostic_digest` (`src/metrics.rs`)

Add `pub fn render_enriched_diagnostic_digest(target: &DiagnoseTarget, config: &Config) -> Result<String, String>`:

1. **Bypass check:**
   - Obtain `let Some(handle) = config.decision_handle()` and verify `target` is `DiagnoseTarget::Corpus(dir)` with `>= MIN_DECIDE_BATCH_ITEMS` (`8`) child session directories; otherwise return `render_diagnostic_digest(target)`.
2. **Compact per-session JSON state & parallel classification:**
   - For up to the `MAX_DECIDE_BATCH_ITEMS` (`64`) newest child sessions, build a compact JSON summary (`<= 4 KiB` per session: session name, terminal/phase outcomes, step/failure/compaction counts, `[DOWNSTREAM RETRY]` presence, and plan/change-summary headings when present).
   - Classify the batch via `handle.decide_batch` on three questions:
     - `silent_defect` (`Bool`: whether a nominally completed run silently dropped scope or masked a defect),
     - `failure_locus` (`Choice`: e.g. `healthy`, `plan_scope`, `ticket_slicing`, `code_gate`, `context_compaction`, `provider_or_tool`), and
     - `diagnostic_value` (`Score` `1..=5`: forensic value of inspecting this session in full).
3. **Enriched Markdown sections & exemplar expansion:**
   - Start with `render_diagnostic_digest(target)?`, then append:
     - **Semantic Corpus Triage (`jeff`):** `failure_locus` counts plus summed `Jeff` `input_tokens` (and estimated USD cost when `config.jeff_input_price()` is `Some`),
     - **Flagged False-Green Sessions:** `TerminalOutcome::Complete` sessions with `p(silent_defect) >= 0.70`, and
     - **High-Value Exemplar Breakdowns:** `render_session_digest` for up to `3` highest-`diagnostic_value` sessions across distinct non-`healthy` `failure_locus` clusters (plus the top flagged false-green session when not already expanded).

### 2. Wire `run_diagnose` (`src/main.rs`)

- Update `run_diagnose` in `src/main.rs` to call `ejaj::metrics::render_enriched_diagnostic_digest(&target, &config)` instead of `render_diagnostic_digest(&target)`.

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/metrics.rs` using scripted `Transport` / `Config::with_jeff` verifying:
  - Single-session targets, corpora with `< 8` sessions, and unconfigured-`Jeff` runs make `0` transport requests and match `render_diagnostic_digest`.
  - An `>= 8`-session corpus flags a false-green `Complete` session (`p(silent_defect) >= 0.70`), renders `failure_locus` distribution and priced `Jeff` input tokens, and expands cluster-diverse top-`diagnostic_value` exemplars.
  - Transport/`504` failures across the batch log `[WARN]` and fall back cleanly to `render_diagnostic_digest`.
- Mark `T49` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/metrics.rs`
- `src/main.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib metrics && cargo test --bin ejaj && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
