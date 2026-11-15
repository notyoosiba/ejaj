# Proposal 20C: Diagnostic Target Resolution and Single-Session Digest (`src/metrics.rs`)

## Problem

Individual trajectory files (`.ejaj/<session>/trajectories/*.traj.json`, often 170–300 KB) and command spill logs (`tools-output/*.log`) exceed the 16 KiB `execute_script` output cap (`src/script.rs:29`). Before wiring corpus aggregation or the `ejaj --diagnose [path]` CLI, `src/metrics.rs` needs deterministic target classification (`Corpus` vs. `Session`) and a bounded single-session Markdown digest summarizing artifacts, run outcomes, trajectory telemetry, deduplicated tool-error samples, and spill-log commands.

---

## Guardrails for Existing `ejaj` Tests & Clippy Policy

- **Keep existing metrics schema and `render_corpus_report` behavior unchanged (`src/metrics.rs`):**
  - Do not change `METRICS_SCHEMA_VERSION`, `RunMetrics` serialization, `persist_run_metrics`, or `render_corpus_report` output.
  - Do not modify `src/loops/agent.rs`; decode trajectory JSON in `src/metrics.rs` using permissive `#[derive(Default, Deserialize)] #[serde(default)]` records alongside `crate::loops::LoopTelemetry` and `crate::api::Message`.
- **Bounded, deterministic output:**
  - Sort trajectory filenames and spill-log filenames lexicographically so digests are deterministic in tests.
  - Cap deduplicated error/rejection samples at 20 single-line entries, each truncated on a UTF-8 character boundary at 200 bytes.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Split rendering into small focused helpers (each at cognitive complexity `<= 15`).
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. Target Resolution & Classification (`src/metrics.rs`)

Add `#[derive(Debug, Clone, PartialEq, Eq)] pub enum DiagnoseTarget { Corpus(PathBuf), Session(PathBuf) }` with `pub fn path(&self) -> &Path` and `pub fn resolve(optional_path: Option<&Path>, root: &Path) -> Result<DiagnoseTarget, String>`:

1. **`None` (default corpus target):**
   - Resolve to `Ok(DiagnoseTarget::Corpus(root.join(".ejaj")))`. A missing `<root>/.ejaj` directory is valid so an uninitialized repository still resolves cleanly.
2. **`Some(path)` (explicit target):**
   - Verify `path` is a readable directory via `fs::read_dir(path)` (returning `Err(error.to_string())` if missing, a regular file, or unreadable).
   - Classify `path` as `DiagnoseTarget::Session(path.to_path_buf())` when it contains any session marker (`metrics.json`, `plan.md`, `spec.md`, `ticket-triage.md`, `queue-report.md`, `review.md`, `change-summary.md`, `trajectories`, `tickets`, or `tools-output`); otherwise classify it as `DiagnoseTarget::Corpus(path.to_path_buf())`.

### 2. Bounded Single-Session Digest (`src/metrics.rs`)

Add `pub fn render_session_digest(dir: &Path) -> Result<String, String>` (returning `Err` only if `dir` itself is unreadable or not a directory):

1. **Artifacts & terminal state:**
   - List present handoff artifacts (`plan.md`, `spec.md`, `ticket-triage.md`, `queue-report.md`, `review.md`, `change-summary.md`).
   - Summarize `RunMetrics` terminal outcome, phase outcomes, retries, and elapsed ms when `metrics.json` is usable (tolerating absent or unusable `metrics.json`), plus ticket status counts/ids decoded from `tickets/queue-status.json` (a JSON object mapping `<ticket_id>` to status strings such as `"completed"`, `"failed"`, `"blocked"`, `"pending"`, `"in_progress"`) when present.
2. **Trajectory table:**
   - Scan `trajectories/*.traj.json` in lexical filename order and render `file`, `phase`, `role`, `model`, `ticket_id`, `attempt`, `steps_taken`, `exit_status`, and `LoopTelemetry` counters (`execute_script_failures`, `bash_failures`, `bash_output_spills`, `rejected_control_tool_calls`, `truncation_recoveries`, `repeated_tool_warnings`, `tier1_compactions`, `tier2_summaries_accepted`, `tier2_summary_failures`), counting unreadable/malformed trajectory files without aborting.
3. **Unique error & rejection samples:**
   - Extract up to 20 deduplicated single-line samples (capped at 200 UTF-8 bytes on a char boundary) from `Role::Tool` trajectory `messages` whose trimmed content starts with `"[ERROR"` or `"Error:"`.
4. **Spill log inventory:**
   - List each regular file in `tools-output/` in lexical order with its byte size and originating command line extracted from `save_spill`'s `Command:\n<command>\n\nOutput:\n` header when present.

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/metrics.rs` covering:
  - `DiagnoseTarget::resolve` for missing default `<root>/.ejaj` (valid `Corpus`), missing or regular-file explicit path (`Err`), session-marker directory (`Session`), and multi-session parent directory (`Corpus`).
  - `render_session_digest` on a session with `metrics.json`, `tickets/queue-status.json`, valid + malformed `.traj.json` files, deduplicated tool-error samples, and `tools-output/*.log` spill headers, as well as a legacy session missing `metrics.json`.
- Mark `T41` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/metrics.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib metrics && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
