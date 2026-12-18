# Proposal 41: Interactive Dirty-Tree Preflight Choice (`src/git.rs`, `src/pipeline.rs`, `src/main.rs`)

## Problem

Every invocation begins with the strict preflight (`git::preflight`,
`src/git.rs:113`): `git status --porcelain --untracked-files=all` must exit 0
with empty output. A dirty tree returns `Step::GitFailed { stage: "preflight" }`
(`src/pipeline.rs:321-326`), `fatal_message` renders
`[ERROR] Cannot start the run: Git preflight failed: ...` (`src/main.rs:291-296`),
and `handle_step` prints it and exits 1 (`src/main.rs:323-331`). The run must be
abandoned; the user has to clean the tree by hand outside `ejaj` and start over.

Three facts make a gentler flow practical:

1. **The strict gate conflates two failure classes.** An unreadable status
   (git missing, not a repository, non-zero exit) is genuinely fatal and must
   stay fatal. A dirty tree is a policy decision the user can make with full
   information.
2. **The "continue" machinery already exists.** `git::preflight_repository`
   (`src/git.rs:131`) accepts a dirty tree, and the `dirty_from_retry` flag
   (`src/pipeline.rs:551-557, 1580-1585`) already downgrades subsequent asks to
   it. The diagnose session already uses the lenient check
   (`src/loops/diagnose.rs:51`).
3. **"Include all changes in the final commit" is what `finalize` already
   does.** `stage_all` is `git add --all` over the whole tree minus `.ejaj`
   (`src/git.rs:1260-1293`), and the default-branch route stashes and commits
   every visible change (`src/git.rs:807-843`). A dirty tree admitted at
   preflight therefore rides into the run's commit with no new recording code.

The strict gate's rationale (`src/git.rs:5-8`) — a run over uncommitted work
cannot attribute its changes — is preserved as the default, but the user may
now make an informed choice instead of being forced to abort. The choice, its
effect on the commit, and the policy used are all disclosed to the user and
recorded in the run metrics, so attribution stays auditable.

## Decisions (settled before this proposal)

1. **Ask on every new dirty state.** The choice is not remembered for the
   process lifetime. A dirty state that appears after the tree has been clean
   asks again.
2. **Stash: pop when safe.** The preflight stash is popped back only after the
   run is recorded and the working tree is clean. A conflicting or skipped pop
   is a non-fatal warning; the stash entry is never lost.
3. **The change summary mentions pre-existing changes** that ride along in the
   commit (continue policy only; stashed changes are not in the commit, so
   they are never mentioned).
4. **Policy is a command-line switch only** (`--dirty=...`). No environment
   variable.
5. **"Continue" relaxes subsequent asks within the session while the tree
   stays dirty**, mirroring `dirty_from_retry` episode semantics.

**Interpretation of decisions 1 and 5 together:** the relaxation is tied to
the dirty *episode*, not to the process lifetime. Choosing "continue" covers
the current run and, through the existing `dirty_from_retry` hook, the runs
that follow while the same tree stays dirty (for example after a retry). Once
the tree is clean again — a completed run committed everything, or the user
cleaned it up — the episode ends and a future dirty state asks again.

## Guardrails for Existing `ejaj` Tests & Contracts

- **Unreadable status stays fatal everywhere.** A spawn failure, a missing
  repository, or a non-zero `git status` keeps returning
  `Step::GitFailed { stage: "preflight", .. }` with today's reason text and
  exit 1. Only the "status succeeded and is non-empty" case becomes askable.
- **The abort path keeps the exact fatal wording.** Choosing abort (or no TTY
  with no flag) must produce the identical
  `[ERROR] Cannot start the run: Git preflight failed: ...` line and exit 1,
  keeping the pinned test at `src/main.rs:770-775` and the CLI expectations in
  `tests/config_cli.rs` (for example
  `when_running_diagnose_given_non_repository_root_then_exits_one_git_preflight_error`)
  green.
- **`--diagnose` and `--metrics` are untouched.** Diagnose keeps its lenient
  `preflight_repository`; metrics stays fully offline. `--dirty` is an
  interactive-mode-only switch.
- **`.ejaj` exclusion is preserved in every new path.** The status read, the
  preflight stash, and the pop all use the existing `STATUS_ARGS` /
  `recorded_change_pathspecs` exclusions (`src/git.rs:39-69, 231-245`), so
  run artifacts never gate, stash, or commit.
- **The finalize sequence is unchanged.** Stash, switch, pull, branch,
  stage, commit, and push keep their exact order, stages, and no-rollback
  semantics (`src/git.rs:773-843`). The new pop happens strictly *after*
  `git::finalize` returns `Ok`, or after a termination that recorded nothing.
- **Pinned prompt bytes stay pinned.** `SUMMARY_SYSTEM_PROMPT` is not touched;
  the pre-existing-changes disclosure goes into the summary kickoff payload
  (the user message built by `kickoff`, `src/loops/summary.rs:306-311`), which
  `tests/prompt_contract.rs` extends without editing pinned system prompts.
- **Metrics lifecycle invariants hold.** `tests/support/metrics_lifecycle_tests.rs:352-373`
  requires that a preflight abort creates no run directory. `NeedsDirtyChoice`
  is returned before any artifact write, so the invariant extends to it:
  asking the user creates no run directory; only an applied choice lets the
  run start (and the existing dirty-tree tests in `tests/pipeline.rs` and
  `tests/support/metrics_lifecycle_tests.rs` are updated to cover both
  `NeedsDirtyChoice` and explicit `DirtyPolicy::Abort`).
- **Clippy and test naming policy.** Cognitive complexity `<= 15`
  (`.clippy.toml`), every new `#[test]` named
  `when_<action>_given_<context>_then_<outcome>` (`tests/guidance.rs`,
  `tests/test_titles.rs`, avoiding banned identifiers such as `summarize`),
  no automated tests for `TODO.md`.
- **Documentation stays STE100.** `README.md` documents `--dirty` in
  Simplified Technical English per `AGENTS.md`.
- `cargo test` remains the offline default with the deterministic transport;
  every new behavior is testable without a live model or network (the
  `ls-remote` check in `ensure_branch_absent` already shows the suite tolerates
  loopback/local refs; the preflight stash needs no remote at all).

## Proposed Design

### 1. Command-line switch (`src/main.rs`)

- Extend `parse_cli_args` with `--dirty=<policy>` accepting exactly
  `stash`, `continue`, or `abort`. Any other value, a missing value, or
  `--dirty` combined with `--metrics` / `--diagnose` is a usage error: one
  `[ERROR]` line and exit 1.
- `CliAction::Interactive` carries `Option<DirtyPolicy>`; the policy is applied
  through a builder `Pipeline::with_dirty_policy(self, policy: Option<DirtyPolicy>) -> Self`
  so existing 3-argument `Pipeline::new` callers stay untouched.
- `CLI_USAGE` (`src/main.rs:344`) becomes
  `Usage: ejaj [--dirty=stash|continue|abort] [--metrics [ejaj-dir]] [--diagnose [path]]`;
  `tests/config_cli.rs:926` and `src/main.rs:1084` usage expectations update
  accordingly.
- Interactive default (no flag) is **ask**: the REPL prompts on a dirty tree.
- When stdin is not a terminal (`std::io::IsTerminal`) and no flag is set, the
  prompt is skipped (before printing `summary` to stdout) and the abort path
  runs — today's exact fatal behavior on stderr and empty stdout. An explicit
  flag works over a pipe.
- A process-wide `--dirty=continue` behaves like an episode flag that is
  already chosen: every ask proceeds leniently on a dirty tree and captures
  pre-existing changes for the summary. `--dirty=stash` stashes at the first
  dirty encounter without prompting. `--dirty=abort` is today's behavior.
### 2. New recoverable step: `Step::NeedsDirtyChoice` (`src/pipeline.rs`)

Add one variant to `Step` (`src/pipeline.rs:123-164`):

```rust
/// The working tree is dirty and the run has not started: the REPL asks the
/// user to stash, continue, or abort before any agent is asked and any
/// artifact is written. `summary` is the grouped, truncated view of the
/// visible changes. `changes` is the untruncated porcelain output the abort
/// reason carries. `can_stash` is false on an unborn HEAD where stashing is
/// impossible.
NeedsDirtyChoice { summary: String, changes: String, can_stash: bool },
```

- `fatal_message` does not match it; `handle_step`'s `_ => Continue` arm does
  not apply either. `handle_line` (`src/main.rs:313-319`) drives the prompt:

```text
let mut step = pipeline.ask(input, &handoff_dir());
while let Step::NeedsDirtyChoice { summary, changes, can_stash } = step {
    if !stdin().is_terminal() {
        step = pipeline.apply_dirty_choice(DirtyChoice::Abort(&changes)).unwrap_err();
        break;
    }
    print summary to stdout;
    let answer = readline at the confirmation prompt (see below);
    step = match answer {
        Cancel => return ReplAction::Continue, // Ctrl-C at dirty>> returns to plan>>
        Abort => pipeline.apply_dirty_choice(DirtyChoice::Abort(&changes)).unwrap_err(),
        choice => match pipeline.apply_dirty_choice(choice) {
            Ok(()) => pipeline.ask(input, &handoff_dir()),
            Err(failed) => failed, // stash failure -> Step::GitFailed, exit 1
        },
    };
}
handle_step(step)
```

- The confirmation prompt uses its own readline prompt (`dirty>> `) on the same
  editor, accepts `s`/`stash` (only when `can_stash` is true), `c`/`continue`,
  `a`/`abort` (case-insensitive), re-prompts on unrecognized input (including
  `s`/`stash` when `can_stash` is false, explaining that stashing requires an
  initial commit), treats end of input (`Eof`) and read errors as abort, and
  treats `Interrupted` (Ctrl-C) as canceling back to `plan>>` without touching
  the tree. The answer line is not added to REPL history.
- `Pipeline::apply_dirty_choice(&mut self, choice: DirtyChoice<'_>) -> Result<(), Step>`
  is a new public method:
  - `Abort(changes)` returns `Err(Step::GitFailed { stage: "preflight", reason })`
    using the exact same `git::dirty_preflight_reason(&self.root, changes)`
    formatter as `git::preflight`, so the fatal wording and exit status are
    identical to today's.
  - `Stash` runs the new `git::preflight_stash` (section 3), stores the
    returned entry identity, and returns `Ok(())`.
  - `Continue` captures the pre-existing visible paths (section 5) and sets the
    episode flag, then returns `Ok(())`.
  - A stash failure (for example an unborn HEAD) returns
    `Err(Step::GitFailed { stage: "stash", .. })` with a readable reason; the
    REPL exits via `handle_step` with the existing non-preflight Git wording.
- After `apply_dirty_choice` returns `Ok(())`, the loop re-calls
  `pipeline.ask` with the *same* input: preflight now sees a clean tree (stash)
  or an admitted episode (continue), so the run starts normally.
### 3. The preflight stash (`src/git.rs`)

New `pub(crate) fn preflight_stash(root: &Path) -> Result<String, GitFailure>`
mirroring `stash_push` (`src/git.rs:897-990`) with three differences:

1. The stash message is `ejaj preflight stash`, distinct from the finalize
   route's `ejaj run changes`, so the two are never confused in
   `git stash list`.
2. An unborn HEAD (`git::head_exists` false) is refused up front with a
   `stage: "stash"` failure naming that stash needs an initial commit. The
   prompt then offers only continue and abort, and `--dirty=stash` fails at
   the stash stage.
3. It returns the new entry's object identity (the existing before/after
   `stash_entries` count check and the clean-tree verification stay, so a push
   that leaves visible changes behind is a failure).

The staging path is unchanged otherwise: extract a shared internal
`stash_push_with(root, message, purpose)` helper from `stash_push` so
`preflight_stash` keeps the exact `unstage_artifact_changes` +
`recorded_change_pathspecs` + `git stash push --include-untracked --quiet`
machinery while emitting preflight-appropriate `stage: "stash"` diagnostics
(not `"before switching to the default branch"`).
### 4. Pipeline state and episode flow (`src/pipeline.rs`)

New fields on `Pipeline`:

- `dirty_policy: Option<DirtyPolicy>` — the CLI override, fixed for the
  process.
- `dirty_episode: bool` — "continue" was chosen and the tree has stayed dirty
  since; suppresses re-asking within the episode (decision 5).
- `preexisting_changes: Option<Vec<String>>` — sorted visible paths captured
  at the moment "continue" is applied; retained across retries until the run
  completes (`Step::Complete`) or the working tree becomes clean.
- `preflight_stash: Option<String>` — the retained stash entry identity of the
  current run.

`preflight_root` (`&mut self`, `src/pipeline.rs:551-557`) becomes:

1. `dirty_from_retry` → lenient `preflight_repository` (unchanged; this is the
   existing episode mechanism and it composes with `dirty_episode`).
2. Otherwise strict `preflight`:
   - `Ok` → clear `dirty_episode` and `preexisting_changes` (the episode is
     over; a future dirty state asks again — decision 1) and proceed.
   - `Err` dirty →
     - `dirty_policy` set → apply it directly (`Continue` / `Stash` / `Abort`);
       note `--dirty=stash` on an unborn HEAD fails here at `stage: "stash"`.
     - `dirty_episode` set → proceed leniently without asking.
     - otherwise → build grouped `summary` and check `git::head_exists` for
       `can_stash`, returning `Step::NeedsDirtyChoice { summary, changes, can_stash }`.
   - `Err` unreadable/not-a-repo → `Step::GitFailed` (unchanged).

`dirty_episode` is set when "continue" is applied and cleared:

- when the tree is observed clean at the top of any later `ask` (the strict
  preflight passed),
- in `finish` on `Step::Complete` (alongside `dirty_from_retry = false` and
  clearing `preexisting_changes`), and
- in `finish` when the post-run `git::preflight` succeeds on a retry (alongside
  `dirty_from_retry = false` and clearing `preexisting_changes`).

A post-run check that finds the tree still dirty keeps `dirty_episode` and
`preexisting_changes` (the retry episode continues; the user is not re-asked
about the same state, and a subsequent completed run still discloses the
pre-existing changes that ride into its commit).
### 5. Pre-existing change capture and summary disclosure (`src/pipeline.rs`, `src/loops/summary.rs`, `src/prompts/summary.rs`)

- **Capture & display summary.** When "continue" is applied (or
  `--dirty=continue` acts), read the NUL-delimited porcelain status
  (`git status --porcelain --untracked-files=all -z -- . :(exclude).ejaj`) so
  paths with spaces/non-ASCII are never C-quoted and leading status spaces (e.g.
  `" M path"`) are never stripped by `.trim()`. Extract each path (noting `-z`
  emits `XY new\0old\0` with the destination path first for `R`/`C`, unlike
  non-`-z` `old -> new`), sort, and deduplicate into `preexisting_changes`.
  For `NeedsDirtyChoice.summary`, group visible entries deterministically by
  status class (staged, unstaged, untracked) with counts; both the display
  summary and the summary-kickoff path list cap at 200 entries followed by
  `+N more`.
- **Summary input.** Keep `pub fn summarize` (`src/loops/summary.rs:96`) at
  its existing 6-argument signature (passing `&[]`) to avoid breaking external/test
  callers; add `preexisting: &[String]` to `summarize_with_metrics_in` (or a
  `summarize_with_preexisting_metrics_in` helper) and `kickoff(outcome, report,
  review, preexisting)`. Empty behaves exactly as today.
- **Kickoff payload.** Place a `pub fn summary_preexisting_section(preexisting: &[String]) -> String`
  helper in `src/prompts/summary.rs` (tested directly by
  `tests/prompt_contract.rs`) and append its output in `kickoff` only when
  `preexisting` is non-empty:

```text
## Pre-existing changes

<one path per line, or "+N more">

These changes were present in the working tree before the run started and are
included in the run's commit alongside the run's own work. Mention them in
the summary as pre-existing changes the commit carries; describe the run's own
work as usual.
```

  The section lives in the user-message kickoff, so `SUMMARY_SYSTEM_PROMPT`
  bytes stay pinned and the summary output format validator is untouched — the
  disclosure is a sentence inside the existing summary body, not a new required
  section.
- **Only continue discloses.** Stash keeps the changes out of the commit (they
  are popped back as uncommitted work, section 6), so `preexisting` is empty
  on every stash path. Abort records no run.
- **Retention across retries.** `summary_pass` (`src/pipeline.rs:1502-1523`)
  reads `&self.preexisting_changes` without clearing it, because an
  uncommitted `Incomplete` / `Stopped` queue run also runs `summary_pass`
  before returning `Step::Retry`. Clearing happens only in `finish` on
`Step::Complete` (or when `git::preflight` observes a clean tree).
### 6. Pop when safe (`src/git.rs`, `src/pipeline.rs`)

New `pub(crate) fn try_pop_preflight_stash(root: &Path, stash: &str) ->
Result<(), String>` in `src/git.rs`: resolve the retained object identity to
its current `stash@{N}` position via `stash_entries` (the same identity
matching `stash_pop` uses, `src/git.rs:1029-1057`), then `git stash pop
--quiet stash@{N}`. It returns `Ok` only on a clean pop; a conflict or a
missing entry returns the diagnostic as `Err`. Because Git leaves a conflicting
entry in the stash list, a failed pop never loses the user's changes.

`Pipeline` runs the pop-when-safe hook on **every** exit from `ask` that
created a preflight stash (including pre-handoff `plan_handoff` early returns):

- **Pre-handoff exit** (`plan_handoff` returns `Step::Retry`): run pop-when-safe
  before returning from `ask`. Because the working tree is clean, the stash
  entry is popped back before returning to `plan>>`.
- **Post-handoff exit** (`run_after_handoff` finished): run pop-when-safe
  **after** `run_after_handoff` (which includes `record_run` / `git::finalize`)
  and **before** `finalize_run`, so `finalize_run` records the accurate
  `stashed-restored` or `stashed-left` outcome in `metrics.json` (the `.ejaj/`
  writes in `finalize_run` are already excluded by `STATUS_ARGS`, and
  `run_triage_clarification` still runs after `finalize_run` so clarification
  time stays excluded from `elapsed_ms`):
  - **Recorded run** (`record_run` succeeded, `src/pipeline.rs:466-468`): the
    tree after a successful `finalize` is clean, so pop runs. On the
    default-branch route the pop lands the user's changes as uncommitted work on
    the summary branch — accepted: they are the user's own changes.
  - **Run that recorded nothing** (retry, blocked triage, fatal non-Git step):
    pop runs only if `git::preflight` confirms the tree is clean; a run that
    left its own uncommitted changes (or an unreadable status) leaves the stash
    in place.
  - **`finalize` failed** (`Step::GitFailed` from `record_run`): never pop —
    the repository is mid-workflow (possibly holding the `ejaj run changes`
    stash) and the preflight stash stays untouched, emitting the left-in-place
    warning and recording `stashed-left`.

Every skip or failure is one non-fatal stderr notice through
`status::shared().stderr_log`:

- left in place: `[WARN] preflight stash 'ejaj preflight stash' was not
  restored: the working tree is not clean. It remains in the stash list
  (git stash list); restore it with git stash pop when ready.`
- pop failed: `[WARN] preflight stash 'ejaj preflight stash' could not be
  reapplied cleanly: <diagnostic>. The stash entry remains in git stash list;
  resolve or reset any conflicted working-tree changes before reapplying.`

The run's `Step` is never altered by a pop outcome: a recorded run stays
`Complete`, and the notice is diagnostic only. The pipeline field is cleared
after the attempt; older entries (from earlier runs, if any were left) remain
in Git's stash list and are named by their message.

### 7. Run metrics (`src/metrics.rs`)

Add one additive field to `RunMetrics` (`src/metrics.rs:143-187`),
`#[serde(default, skip_serializing_if = "Option::is_none")] pub dirty_handling: Option<DirtyHandling>`,
with `#[serde(rename_all = "kebab-case")]` labels `continued`,
`stashed-restored`, and `stashed-left`, plus `None` for a clean-start run
(`aborted` is omitted because preflight aborts create no run directory or
metrics file). The field is optional and additive: existing `.ejaj` records
keep validating under `METRICS_SCHEMA_VERSION = 2` (`src/metrics.rs:36, 825`)
because the offline reader treats the absent field as `None`; no schema bump is
proposed, and the `--metrics` scorecard may show dirty-handling counts
conditionally when at least one analyzed run has `dirty_handling.is_some()`
(leaving clean-run scorecard output unchanged). `finalize_run`
(`src/pipeline.rs:480-523`) records `dirty_handling` from the preflight/pop
outcome of the run it is finalizing and resets the per-run field.
## Tests & Tracker Update

- **`tests/config_cli.rs` & `src/main.rs:1084`:** updated `CLI_USAGE`;
  `--dirty` valid values, invalid value, missing value, and combination with
  `--metrics` / `--diagnose` as usage errors; the existing preflight error
  expectations stay green through the abort path.
- **`tests/pipeline.rs`:**
  - update the four existing dirty-repo preflight tests (`5590`, `5639`, `5737`,
    `14480`) to cover `Step::NeedsDirtyChoice` (with grouped, truncated summary
    and `can_stash`) and explicit `DirtyPolicy::Abort` -> `Step::GitFailed {
    stage: "preflight", .. }` with no artifact and no run directory created.
  - `apply_dirty_choice(Stash)` → run proceeds on a clean tree; the final
    commit excludes the stashed changes; the entry carries
    `ejaj preflight stash`; `.ejaj` never enters it.
  - `apply_dirty_choice(Continue)` → run proceeds; the final commit includes
    the pre-existing changes; the scripted summary request carries the
    `## Pre-existing changes` section with the captured paths (including when
    an earlier `Continue` retry ran `summary_pass` without committing).
  - episode semantics: continue + retry leaving a dirty tree → the next ask
    proceeds leniently without a prompt; a clean tree or `Complete` run → a
    later dirty state prompts again.
  - pop when safe: recorded run with a clean tree → entry popped and changes
    restored uncommitted; pre-handoff `TurnEnd` → entry popped; dirty tree at
    end or `finalize` failure → entry left with the WARN and `stashed-left`
    recorded; pop conflict → entry survives, WARN, and the run's `Step` is
    unchanged.
  - unborn HEAD → stash refused at the stash stage; `NeedsDirtyChoice` sets
    `can_stash: false`; `--dirty=stash` fails with the readable reason.
  - unreadable status / non-repository → unchanged `GitFailed` preflight
    (existing suite stays green).
- **`tests/support/metrics_lifecycle_tests.rs`:** `dirty_handling` recorded per
  policy (`continued`, `stashed-restored`, `stashed-left`, `None`); update
  `352-373` to cover both `NeedsDirtyChoice` and `DirtyPolicy::Abort` leaving
  no run directory.
- **`tests/common/mod.rs`:** helpers to plant a dirty tree (the baseline-commit
  helpers around `tests/common/mod.rs:2632-2839` already exist) and a scripted
  summary interface that captures the kickoff's pre-existing section.
- **`src/main.rs` unit tests:** prompt parsing (`s`/`c`/`a`, case-insensitive,
  `s` rejected when `!can_stash`, unrecognized re-prompts, `Eof` → abort,
  `Interrupted` → `Continue`); abort wording preserved (the pinned test at
  `src/main.rs:770-775` stays green); non-TTY default is abort with empty
  stdout.
- **`tests/prompt_contract.rs`:** `summary_preexisting_section` shape when
  pre-existing is non-empty and empty; `SUMMARY_SYSTEM_PROMPT` bytes unchanged.
- **`README.md`:** `--dirty` documented in STE100.
- **`TODO.md`:** add the Proposal 41 tracker row and mark it `[x]` once
  implementation and verification pass.

## Affected Files

- `src/git.rs` — `dirty_preflight_reason`, `preflight_stash` (sharing
  `stash_push_with`), `try_pop_preflight_stash`, NUL-delimited porcelain path
  capture
- `src/pipeline.rs` — `DirtyPolicy`, `DirtyChoice`, `Pipeline::with_dirty_policy`,
  `Step::NeedsDirtyChoice`, `apply_dirty_choice`, preflight/episode state,
  summary wiring, pop-when-safe hook, metrics field
- `src/main.rs` — `--dirty` parsing, `CLI_USAGE` (+ unit test at `1084`),
  prompt loop, TTY default, `handle_step` arm
- `src/loops/summary.rs`, `src/prompts/summary.rs` — `preexisting` parameter on
  internal metrics/kickoff path, `summary_preexisting_section`
- `src/metrics.rs` — additive `RunMetrics::dirty_handling` (`DirtyHandling`)
- `README.md` — STE100 flag documentation
- `tests/config_cli.rs`, `tests/pipeline.rs`, `tests/common/mod.rs`,
  `tests/support/metrics_lifecycle_tests.rs`, `tests/prompt_contract.rs`
- `TODO.md` - tracker row
## Verification

```bash
cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --all --check
```

## Explicitly Not Changed

- The finalize recording sequence, its stages, and its no-rollback semantics.
- `--diagnose` session opening and `--metrics` offline scanning.
- `.ejaj` exclusion from status reads, stashes, and commits.
- Fatal handling of unreadable status, missing git, and non-repository roots.
- `dirty_from_retry` behavior for a run's own leftover changes.