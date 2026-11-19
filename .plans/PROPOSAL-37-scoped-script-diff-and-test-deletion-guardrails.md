# Proposal 37: Path-Scoped `tools.diff(path?)` and Unintended Test-Deletion Guardrails (`src/script.rs`, `src/prompts/`)

## Problem

In `grainbygrain` runs `20261119-080956` and `20261119-084938`, an `execute_script` bulk edit in `Phase::Code` overwrote a 16,700-line test file via `tools.write` with a buggy line-splicing helper, silently deleting 76 `it(...)` tests across 5 unrelated suites and dropping two `describe` closers; the subsequent repair run then inspected only brace balance on the live file rather than `tools.diff` against `HEAD`, closing the braces and cementing the silent test loss:

1. **`tools.diff()` has no path filter (`src/script.rs:640-720`, `src/prompts/code.rs:140-141`):**
   - `tools.diff()` always materializes the entire repository unified diff. When multiple files are modified and one file's diff exceeds `OUTPUT_LIMIT_BYTES = 16_384`, agents cannot request `tools.diff("tests/appViewLoop.test.ts")` for one path without parsing or truncating the full-repo diff.
2. **No post-write test-deletion check in `Phase::Code` or `Phase::Review` (`src/prompts/code.rs`, `src/prompts/review.rs`):**
   - `CODE_TDD_DISCIPLINE` (`src/prompts/code.rs:205-260`) does not require auditing removed test definitions (`#[test]`, `it(`, `test(`) via `tools.diff(path)` after scripted multi-block edits or `tools.write` rewrites.
   - `REVIEW_SYSTEM_PROMPT` (`src/prompts/review.rs:22-52`) checks keeper categories for new behavior but does not explicitly flag unrequested deletion of existing test cases in `tools.diff()` as a blocking regression.
3. **Dirty-tree repair runs only mandate `tools.diff()` on `[DOWNSTREAM RETRY]` (`src/prompts/plan.rs:38-49`, `src/prompts/spec.rs:11-16`):**
   - When a user starts a fresh session on an already-dirty working tree (e.g. `plan>> fix tests/appViewLoop.test.ts`), neither `PLAN_SYSTEM_PROMPT` nor `SPEC_SYSTEM_PROMPT` requires checking `tools.diff(path)` to separate intended changes from accidental deletions/truncations relative to `HEAD`.

---

## Guardrails for Existing `ejaj` Tests & Prompt Contracts

- **Preserve zero-argument `tools.diff()` behavior byte-for-byte (`src/script.rs:1895-2040`):**
  - `tools.diff()` and `tools.diff(undefined)` must produce the exact same output and error behavior (including before the first commit and outside a git repository) as today.
  - Apply the existing root-confinement and forbidden-directory checks (`.git`, `target`, and `.ejaj` unless `artifact_access` is unaffected—keep `.ejaj` excluded from `tools.diff` in all phases) to `path`.
- **Honor every pinned prompt substring, heading order, and forbidden phrase (`tests/prompt_contract.rs`, `src/prompts/mod.rs:72-81`, `src/prompts/*/tests`):**
  - Never introduce any forbidden phrase (`"authorization header"`, `"access control"`, `"permission check"`, `"authenticate"`, `"at most "`, `"no more than "`, `"maximum of "`, `"upper limit"`).
  - Keep all existing pinned sentences, template headings, and section orders in `PLAN_SYSTEM_PROMPT`, `SPEC_SYSTEM_PROMPT`, `CODE_SYSTEM_PROMPT`, `CODE_TDD_DISCIPLINE`, and `REVIEW_SYSTEM_PROMPT` intact.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`).**

---

## Proposed Design

### 1. Add Optional `path?: string` to `tools.diff(path?)` (`src/script.rs`)

1. Update the QuickJS `diff` binding signature from `fn()` to accept `Opt<String>` (`tools.diff(path?: string): string`):
   - When `path` is `None` (or `undefined`), run the existing repository-wide diff unchanged.
   - When `Some(raw_path)` is provided, validate and normalize the relative path under `Capabilities::root` (rejecting empty paths, `..` escapes, absolute paths, `.git`, `target`, and `.ejaj`, matching `read`/`grep` confinement), then scope both the `HEAD`-diff / index+worktree diff and untracked-file diff strictly to that relative pathspec.
2. Update `declare namespace tools` in `src/prompts/code.rs:140-141` (and read-only tool descriptions in `plan.rs`, `spec.rs`, `tickets.rs`, `triage.rs`, `review.rs`, `diagnose.rs` where `tools.diff()` is documented) to `tools.diff(path?: string)`.

### 2. Guard Against Silent Test Wipeouts Across `Plan`, `Spec`, `Code`, and `Review` (`src/prompts/`)

1. **`src/prompts/code.rs` (`CODE_TDD_DISCIPLINE`):**
   - Prefer `tools.replace` over whole-file `tools.write` for localized edits in existing files. Whenever removing obsolete tests or rewriting an existing test file with `tools.write`, inspect `tools.diff(path)` before running the gate and confirm that every deleted test definition (`#[test]`, `it(`, `test(`) belongs to behavior this ticket intentionally removes or replaces—never collateral deletions from line-range or regex splicing.
2. **`src/prompts/plan.rs` & `src/prompts/spec.rs` (dirty-tree reconnaissance):**
   - During initial read-only reconnaissance on any code-related request, check `tools.diff()` (and `tools.diff(path)` on affected files) whenever uncommitted working-tree changes are present—not only under `[DOWNSTREAM RETRY]`—so repair plans distinguish intentional prior edits from truncated hunks or accidentally deleted tests against `HEAD`.
3. **`src/prompts/review.rs` (`keeper_coverage` & `code_and_scope`):**
   - Require checking `tools.diff()` (and `tools.diff(path)` on large test diffs) for deleted test cases in modified test files, treating unrequested deletion of existing behavioral tests outside removed scope as a blocking regression.

### 3. Unit & Contract Test Coverage

- `src/script.rs`: unit tests for `tools.diff("path/to/file")` covering modified tracked file, staged file, untracked file, clean/non-matching path returning `""`, pre-initial-commit repository, and rejected `..` / `.git` / `target` / `.ejaj` paths.
- `tests/prompt_contract.rs` & `src/prompts/*/tests`: contract checks verifying `tools.diff(path?)` and test-deletion / dirty-tree diff audit rules are present while all existing pinned prompt literals and forbidden-phrase exclusions hold.
- Mark `T52` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/script.rs`
- `src/prompts/code.rs`
- `src/prompts/plan.rs`
- `src/prompts/spec.rs`
- `src/prompts/tickets.rs`
- `src/prompts/triage.rs`
- `src/prompts/review.rs`
- `src/prompts/diagnose.rs`
- `tests/prompt_contract.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib script && cargo test --lib prompts && cargo test --test prompt_contract && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
