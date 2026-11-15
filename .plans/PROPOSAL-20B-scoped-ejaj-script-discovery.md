# Proposal 20B: Scoped Explicit-`.ejaj` Discovery and Search in `execute_script` (`src/script.rs`)

## Problem

`AGENTS.md` requires that normal pipeline phases (`Plan`, `Spec`, `Tickets`, `Triage`, `Code`, `Review`, `Summary`) never read state from `.ejaj/`, so `host_list` and `host_grep` in `src/script.rs:936-1061` unconditionally exclude `.ejaj/` via `RUN_ARTIFACT_PATHSPEC` and `!is_run_artifact(path)`.

For `ejaj --diagnose` (`Phase::Diagnose`), however, the diagnostic agent needs opt-in, strictly read-only `tools.list` and `tools.grep` access when—and **only** when—it passes an explicit `.ejaj` glob (`".ejaj"` or `".ejaj/..."`), without exposing `.ejaj/` to any other phase or to default/non-`.ejaj` globs.

---

## Guardrails for Existing `ejaj` Tests & Architecture

- **Keep `.ejaj/` completely invisible to all 7 pipeline phases (`AGENTS.md`, `src/script.rs:3062-3165`):**
  - `Capabilities::for_phase` for `Plan`, `Spec`, `Tickets`, `Triage`, `Code`, `Review`, and `Summary`, as well as `Capabilities::read_only` and `Capabilities::read_write`, must keep `allow_ejaj_records: false`.
  - Keep `pub fn host_list(root: &Path, glob: Option<&str>)` unchanged (`allow_ejaj_records = false`).
  - Keep all existing `.ejaj` exclusion tests in `src/script.rs` (`when_searching_files_given_explicit_ejaj_glob_then_omits_artifacts`, `when_listing_files_given_explicit_ejaj_glob_then_omits_artifacts`, and `when_discovering_files_given_tracked_and_untracked_ejaj_paths_then_returns_only_ordinary_files`) **unchanged and passing**.
- **Keep default/non-`.ejaj` globs and `tools.diff()` excluding `.ejaj/` even in `Phase::Diagnose`:**
  - Even when `allow_ejaj_records` is `true`, `tools.list()` with no glob or an ordinary glob (`"*.rs"`, `"*.md"`), `tools.grep(pattern)` with no glob or an ordinary glob, and `tools.diff()` must continue to exclude `.ejaj/`. Only explicit `.ejaj` globs (`".ejaj"` or `".ejaj/..."`, after stripping leading `./`) inspect `.ejaj/`.
  - Always filter out `.ejaj/.gitignore` from `.ejaj` listing and grep results.
- **Zero write bindings in `Phase::Diagnose` (`src/script.rs:2111-2139`):**
  - Include `Phase::Diagnose` in `design_phases_expose_only_read_only_bindings` so `Object.keys(tools).sort()` is pinned to `["diff","grep","list","read"]` and `tools.write` fails.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. `allow_ejaj_records` on `Capabilities` (`src/script.rs:48-87`)

1. Add `pub allow_ejaj_records: bool` to `Capabilities`:
   - `Capabilities::for_phase(phase)`: `writable: matches!(phase, Phase::Code)`, `allow_ejaj_records: matches!(phase, Phase::Diagnose)`.
   - `Capabilities::read_only` and `Capabilities::read_write`: `allow_ejaj_records: false`.
   - `Capabilities::with_root`: preserves both `self.writable` and `self.allow_ejaj_records`.
   - Add `pub fn with_ejaj_records(mut self, allow: bool) -> Self` for focused unit tests.
2. Add `Phase::Diagnose` to `design_phases_expose_only_read_only_bindings` (`src/script.rs:2116`).

### 2. Explicit `.ejaj` Glob Detection & Git-Backed Discovery (`src/script.rs:450-476, 936-1061`)

1. Add `fn is_explicit_ejaj_glob(pattern: &str) -> bool`:
   - Strip repeated leading `./` prefixes and return `true` iff the remainder equals `".ejaj"` or starts with `".ejaj/"`.
2. Dispatch `tools.list` and `tools.grep` in `install_tools` using `caps.allow_ejaj_records`:
   - When `!allow_ejaj_records` or `!glob.filter(|g| !g.is_empty()).is_some_and(is_explicit_ejaj_glob)`, delegate directly to the unchanged `host_list` / `host_grep` paths (which keep `RUN_ARTIFACT_PATHSPEC` and `!is_run_artifact`).
   - When `allow_ejaj_records` is `true` and a non-empty `glob` satisfies `is_explicit_ejaj_glob`:
     - Validate `validate_glob(pattern)?` first (And in `grep`, reject an empty `pattern` with `"tools.grep: `pattern` must not be empty"` first).
     - If `!root.join(".ejaj").exists()`, return `Ok(Vec::new())` immediately.
     - **Listing (`list_ejaj_records`):** run `git ls-files --cached --others -- <pattern>` in `root` (omitting `--exclude-standard` and `RUN_ARTIFACT_PATHSPEC` so root/`.ejaj` `.gitignore` rules do not hide untracked artifacts), returning non-empty lines excluding `".ejaj/.gitignore"` (after stripping any leading `"./"`).
     - **Grepping (`grep_ejaj_records`):** run `git grep -n -z --no-index -I --no-color -e <pattern> -- <glob_pattern>` in `root`, handling exit code `1` as empty matches, enforcing `GREP_MATCH_LIMIT = 1_000` and `cap_grep_line(text, GREP_LINE_MAX_BYTES)`, and excluding `".ejaj/.gitignore"` (after stripping any leading `"./"`).

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/script.rs` verifying:
  - `Capabilities::for_phase(Phase::Diagnose)` enables `allow_ejaj_records` with `writable == false`, while all 7 pipeline phases, `read_only`, and `read_write` keep `allow_ejaj_records == false`.
  - Under `Phase::Diagnose`, explicit globs (`".ejaj"`, `".ejaj/**"`, `"./.ejaj/**/*.log"`) list and grep ignored/untracked `.ejaj/` files while excluding `.ejaj/.gitignore`, returning `[]` cleanly when `.ejaj/` is absent, and rejecting `..` or `/` globs.
  - Under `Phase::Diagnose`, omitted globs, ordinary globs (`"*.md"`), and `tools.diff()` still omit `.ejaj/` files.
- Mark `T40` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/script.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib script && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
