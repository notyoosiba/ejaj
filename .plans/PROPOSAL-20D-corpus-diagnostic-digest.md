# Proposal 20D: Multi-Session Corpus Diagnostic Digest (`src/metrics.rs`)

## Problem

`DiagnoseTarget` and `render_session_digest` (`src/metrics.rs`) summarize a single `.ejaj/<session>/` directory, while `ejaj --diagnose` with no path (or a corpus directory) needs a bounded corpus-level `render_diagnostic_digest` that combines `render_corpus_report` with a deterministic **Recent & Incomplete Sessions** table and expands the most informative sessions without exceeding prompt budgets.

---

## Guardrails for Existing `ejaj` Tests & Clippy Policy

- **Keep `render_corpus_report` and `render_session_digest` contracts intact (`src/metrics.rs`):**
  - Do not alter `METRICS_SCHEMA_VERSION`, `RunMetrics`, `render_corpus_report`, or `render_session_digest` behavior.
- **Bounded, deterministic corpus output:**
  - Sort direct child session directories lexicographically.
  - Cap the **Recent & Incomplete Sessions** table to the 15 newest child session directories plus any non-complete child sessions, and expand full `render_session_digest` breakdowns for at most 2 sessions (the newest session, plus the newest incomplete session when different).
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Keep every helper at cognitive complexity `<= 15`.
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. Unified `render_diagnostic_digest` Entry Point (`src/metrics.rs`)

Add `pub fn render_diagnostic_digest(target: &DiagnoseTarget) -> Result<String, String>`:

1. **`DiagnoseTarget::Session(dir)`:**
   - Delegate directly to `render_session_digest(dir)`.
2. **`DiagnoseTarget::Corpus(dir)`:**
   - Start with `render_corpus_report(dir).map_err(|e| e.to_string())?`.
   - Collect direct child session directories of `dir` in lexical order (treating `io::ErrorKind::NotFound` on `dir` as zero child sessions).
   - When zero child session directories exist, append a section noting `0 sessions found` and return.
   - Otherwise:
     - Summarize each selected child session (the 15 newest child directories in lexical order plus any child session whose `metrics.json` is absent, unusable, or has `terminal_outcome != TerminalOutcome::Complete`) in a **Recent & Incomplete Sessions** Markdown table showing `session`, `outcome`, `steps`, `tool_failures` (`execute_script_failures + bash_failures + rejected_control_tool_calls`), and `compactions` (`tier1_compactions + tier2_summaries_accepted`).
     - Append full `render_session_digest` sections for the newest child session directory and, when the newest incomplete session differs from the newest session, for that newest incomplete session as well.

### 2. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/metrics.rs` verifying:
  - `render_diagnostic_digest` delegates `DiagnoseTarget::Session` to `render_session_digest`.
  - Missing and empty corpus directories render the corpus report plus `0 sessions found` cleanly.
  - A multi-session corpus (> 15 sessions, mixing `Complete`, `Retry`, and metrics-free sessions) bounds the Recent & Incomplete table to the 15 newest plus older incomplete sessions and expands both the newest session and the newest incomplete session.
- Mark `T42` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/metrics.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib metrics && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
