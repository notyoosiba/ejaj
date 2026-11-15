# Proposal 20F: Interactive Read-Only `ejaj --diagnose [path]` CLI and `diagnose>> ` REPL (`src/main.rs`, `tests/config_cli.rs`)

## Problem

With `DiagnoseTarget` and `render_diagnostic_digest` in `src/metrics.rs`, `diagnose_kickoff` in `src/prompts`, and `loops::diagnose::Session` in `src/loops`, the binary in `src/main.rs` needs `--diagnose [path]` CLI parsing, pre-configuration target validation, initial Turn 1 diagnosis execution, and the interactive `diagnose>> ` follow-up REPL.

---

## Guardrails for Existing `ejaj` Tests & Architecture

- **Update `CLI_USAGE` in lockstep (`src/main.rs:342, 737`, `tests/config_cli.rs:890`):**
  - Update `CLI_USAGE` to `"Usage: ejaj [--metrics [ejaj-dir] | --diagnose [path]]"` and update the exact usage assertions in both `src/main.rs` and `tests/config_cli.rs`.
  - Keep zero-argument interactive startup (`CliAction::Interactive`) and zero-key offline `--metrics` (`CliAction::Metrics`) behavior completely unchanged.
- **Validate explicit target paths before provider configuration:**
  - When `ejaj --diagnose <path>` supplies an explicit path that does not exist or is a regular file, fail fast with `[ERROR] Could not read the diagnostic target at <path>: ...` and exit status `1` **before** `load_dotenv()` / `configured()` (matching `--metrics` ergonomics on bad paths).
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Keep `parse_cli_args`, `run_diagnose`, and the `diagnose>> ` REPL helper small (cognitive complexity `<= 15`).
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. CLI Argument Parsing (`src/main.rs`)

1. Add `const DIAGNOSE_FLAG: &str = "--diagnose";` and `CliAction::Diagnose(Option<PathBuf>)` in `parse_cli_args`:
   - `["--diagnose"]` -> `Ok(CliAction::Diagnose(None))`
   - `["--diagnose", path]` when `!is_flag(path)` -> `Ok(CliAction::Diagnose(Some(PathBuf::from(path))))`
   - Reject flag-shaped paths (`["--diagnose", "--verbose"]`, `["--diagnose", "-"]`) and extra positional arguments (`["--diagnose", "a", "b"]`) with `Err(CliUsageError)`.
2. Update `CLI_USAGE` to `"Usage: ejaj [--metrics [ejaj-dir] | --diagnose [path]]"`.

### 2. `run_diagnose` & `diagnose>> ` REPL (`src/main.rs`)

Dispatch `Ok(CliAction::Diagnose(optional_path)) => run_diagnose(optional_path)` in `main()`:

1. **Pre-config explicit target check:**
   - If `Some(explicit)` was supplied, resolve relative paths against `env::current_dir()` before changing directories and validate via `ejaj::metrics::DiagnoseTarget::resolve(Some(&resolved), Path::new("."))`; on `Err(reason)`, log `[ERROR] Could not read the diagnostic target at {}: {reason}` (displaying the user-supplied `explicit` path) to stderr and `exit(1)`.
2. **Environment, root & session startup:**
   - Run `load_dotenv()`, `let config = configured();`, `let root = enter_project_root();`, and `let scope = scope_notice(&root);`.
   - Open `ejaj::loops::diagnose::Session::open(&config, &scope, &root)`; on `Err(reason)`, log `[ERROR] Git preflight failed: {reason}` to stderr and `exit(1)`.
3. **Digest & Turn 1 diagnosis:**
   - Resolve `target` (`DiagnoseTarget::resolve(None, Path::new(&root))` when `optional_path` was `None`), render `ejaj::metrics::render_diagnostic_digest(&target)` (exiting `1` with `[ERROR] Could not read the diagnostic target at ...` on error), and call `session.ask(&ejaj::prompts::diagnose_kickoff(&target_label, &digest))`.
   - If Turn 1 returns `Outcome::Failed(kind)`, log `[ERROR] Diagnostic pass ended early ({})` (`kind.label()`) to stderr and `exit(1)`.
4. **Interactive `diagnose>> ` REPL:**
   - Initialize `line_editor()` + `bind_repl_keys(&mut rl)` and loop on `rl.readline("diagnose>> ")`:
     - Ignore blank/whitespace-only lines.
     - Send non-blank lines to `session.ask(trimmed)`; on `Outcome::Failed(kind)`, log `[WARN] Diagnostic agent ended early ({}); still at diagnose>>.` and continue.
     - Continue on `ReadlineError::Interrupted`, and break cleanly (exit `0`) on `ReadlineError::Eof`.

### 3. Tracker & Test Coverage

- Add caller-intent unit tests in `src/main.rs` covering `--diagnose`, `--diagnose <dir>`, and rejected `--diagnose` flag/extra-arg forms with the updated `CLI_USAGE`.
- Update `CLI_USAGE` expectations in `tests/config_cli.rs` and add black-box CLI tests verifying missing/file `--diagnose <bad-path>` exits `1` with `[ERROR] Could not read the diagnostic target at ...` before provider credential checks, while `--diagnose` outside a Git repo fails Git preflight cleanly.
- Mark `T44` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/main.rs`
- `tests/config_cli.rs`
- `TODO.md`

## Verification

```bash
cargo test --bin ejaj && cargo test --test config_cli && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
