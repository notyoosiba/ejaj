# Proposal 20E: Diagnostic System Prompt and Read-Only Session Loop (`src/prompts/diagnose.rs`, `src/loops/diagnose.rs`)

## Problem

With `Phase::Diagnose` routing (`src/tools.rs`, `src/config.rs`) and scoped explicit-`.ejaj` discovery (`src/script.rs`) in place, the library crate needs the dedicated diagnostic prompt and stateful read-only `loops::diagnose::Session` before wiring the binary CLI and REPL in `src/main.rs`.

---

## Guardrails for Existing `ejaj` Tests & Architecture

- **Keep `mod git;` private in `src/lib.rs` and leave `PLAN_SYSTEM_PROMPT` / `Pipeline` untouched:**
  - `src/lib.rs:10` keeps `mod git;` private to the library crate. Call `crate::git::preflight_repository` inside `src/loops/diagnose.rs` (`diagnose::Session::open`) rather than widening `mod git;` visibility.
  - Do not modify `src/prompts/plan.rs` or `src/pipeline.rs`, and avoid all forbidden prompt phrases pinned by `tests/prompt_contract.rs` and `src/prompts/review.rs`.
- **Strictly read-only — zero writes to `.ejaj/` or the working tree:**
  - Run `agent::run_agent_loop_with_context` with `Phase::Diagnose`, `Source::None`, and `InvocationContext { root: Some(&self.root), session_dir: None, ticket_id: None, attempt: None }` so `save_trajectory` writes nothing to disk.
  - Allow dirty working trees (`git::preflight_repository`, unlike `git::preflight`) so operators can diagnose uncommitted post-failure state while still rejecting non-repositories.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. Diagnostic Prompt (`src/prompts/diagnose.rs`, `src/prompts/mod.rs`)

Add `src/prompts/diagnose.rs` and re-export `DIAGNOSE_SYSTEM_PROMPT` and `diagnose_kickoff` from `src/prompts/mod.rs`:

- `pub const DIAGNOSE_SYSTEM_PROMPT: &str`:
  - Frames `ejaj --diagnose` as a strictly **read-only** forensic and self-improvement session that outputs Markdown to stdout and never creates, edits, or deletes files.
  - Instructs the model to read `AGENTS.md` and `README.md` when present, use `tools.diff()` to inspect uncommitted working-tree changes, and use explicit `.ejaj` globs (`tools.list(".ejaj/**")`, `tools.grep(pattern, ".ejaj/**")`, `tools.read(".ejaj/<session>/...", startLine?, endLine?)`) while filtering parsed `.traj.json` data in JavaScript so return values fit inside the 16 KiB `execute_script` cap.
  - Directs Turn 1 to produce a structured Markdown diagnosis covering: (1) executive summary of corpus/session health, (2) concrete failure modes, retries, or step/token bottlenecks backed by `.ejaj/` evidence, (3) root-cause mapping to exact `ejaj` source modules/prompts/validators, and (4) prioritized fix recommendations; on follow-up turns, answer questions concisely using read-only inspection.
- `pub fn diagnose_kickoff(target_label: &str, digest: &str) -> String`:
  - Formats the Turn 1 user message naming `target_label` and embedding the pre-computed Markdown `digest`.

### 2. Read-Only Diagnostic Session (`src/loops/diagnose.rs`, `src/loops/mod.rs`)

Add `pub mod diagnose;` in `src/loops/mod.rs` defining:

- `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Outcome { TurnEnd, Failed(FailureKind) }`.
- `pub struct Session` holding `config: Config`, `root: PathBuf`, and `messages: Vec<Message>` seeded with `Message::system(format!("{DIAGNOSE_SYSTEM_PROMPT}{scope}"))`.
- `pub fn open(config: &Config, scope: &str, root: impl AsRef<Path>) -> Result<Session, String>`: runs `crate::git::preflight_repository(root.as_ref()).map_err(|f| f.reason)?` and constructs `Session`.
- `pub fn in_root(config: &Config, scope: &str, root: impl AsRef<Path>) -> Session`: constructs `Session` without running `git` subprocesses for deterministic unit tests.
- `pub fn ask(&mut self, input: &str) -> Outcome`: clears `reasoning_content` on earlier messages, appends `Message::user(input)`, and drives `agent::run_agent_loop_with_context` under `Phase::Diagnose`, `Source::None`, and `InvocationContext { root: Some(&self.root), session_dir: None, ticket_id: None, attempt: None }`, mapping `Stop::TurnEnd => Outcome::TurnEnd` and `Stop::Failed(kind) => Outcome::Failed(kind)`.

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/prompts/diagnose.rs` and `src/loops/diagnose.rs` verifying:
  - `DIAGNOSE_SYSTEM_PROMPT` and `diagnose_kickoff` include read-only rules, explicit `.ejaj/**` inspection guidance, and the supplied target label and digest.
  - `Session::open` succeeds on a dirty Git working tree and fails with a clear reason outside a Git repository.
  - `Session::ask` executes read-only `execute_script` calls (including explicit `.ejaj/**` reads/listings), preserves multi-turn conversation while clearing prior `reasoning_content`, and writes zero trajectory files under `.ejaj/`.
- Mark `T43` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/prompts/mod.rs`
- `src/prompts/diagnose.rs`
- `src/loops/mod.rs`
- `src/loops/diagnose.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib prompts && cargo test --lib loops::diagnose && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
