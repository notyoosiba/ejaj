# Proposal 38: Removed-Surface Consumer Sweep and Cross-Test Coupling Audit (`src/prompts/spec.rs`, `src/prompts/tickets.rs`, `src/prompts/triage.rs`)

## Problem

When a feature removes or renames an existing UI control, selector, `data-*` action, CLI flag, or public symbol across multiple vertical-slice tickets, two planning/triage blind spots allow broken test files to escape per-ticket gates:

1. **Incomplete consumer test sweep in `Phase::Spec` and `Phase::Tickets` (`tests/uploadFlow.test.ts` blind spot):**
   - In `grainbygrain` run `20261119-080956`, removing `data-action="upload-photo"` from the HUD updated 5 test files that matched `.hud-row` / `.hud-control`, **but never grepped `tests/` for `upload-photo`**, leaving `tests/uploadFlow.test.ts` (7 tests) untouched and un-gated across all 3 tickets.
2. **Cross-ticket test-file coupling order hazard (`tests/pwaAndIntegration.test.ts` → `tests/appViewLoop.test.ts` blind spot):**
   - Ticket 01 gated `tests/pwaAndIntegration.test.ts`, which passed because `tests/appViewLoop.test.ts` still contained `describe('mounted audio toggle'`.
   - Ticket 03 then removed `describe('mounted audio toggle'` from `tests/appViewLoop.test.ts` with a gate running only `tests/appViewLoop.test.ts`, silently breaking `tests/pwaAndIntegration.test.ts:3924` without any downstream ticket gate re-running it.

---

## Guardrails for Existing `ejaj` Tests & Prompt Contracts

- **Preserve every pinned prompt literal and structural invariant in `tests/prompt_contract.rs` and `src/prompts/*/tests`:**
  - **`SPEC_SYSTEM_PROMPT` (`tests/prompt_contract.rs:425-720`):** Keep template headings, section order, architectural-only testing policy (never prescribing `cargo test ...`, `npm test`, or shell gate commands in `SPEC_SYSTEM_PROMPT`), and zero forbidden phrases (`"at most "`, `"no more than "`, `"maximum of "`, `"upper limit"`, `"authorization header"`, `"access control"`, `"permission check"`, `"authenticate"`).
  - **`TICKETS_SYSTEM_PROMPT` (`tests/prompt_contract.rs:822-942`):**
    - Keep `TICKETS_SYSTEM_PROMPT.matches("expand, migrate, contract").count() == 1` (`tests/prompt_contract.rs:878-884`).
    - Keep the `only sources of task scope` line free of `"Plan"` and `".plan/"` (`tests/prompt_contract.rs:917-929`).
    - Keep gates target-scoped (never prescribing bare repository-wide `cargo test` or `npm test`).
  - **`TRIAGE_SYSTEM_PROMPT` (`tests/prompt_contract.rs:944-1045`, `src/prompts/triage.rs:85-111`):**
    - Keep `TRIAGE_LEGACY_STEP_TWO_NEEDLES`, shared-story narrowing wording, narrow-gate acceptance wording (`"A gate that selects the touched module or one focused test target is narrow rather than incomplete"`), and closed wire state names (`ready-for-agent`, `ready-for-human`, `needs-info`, `done`, `wontfix`).
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`).**

---

## Proposed Design

### 1. Exhaustive Removed/Renamed Identifier Sweep in `SPEC_SYSTEM_PROMPT` (`src/prompts/spec.rs`)

In `## Workflow` Step 1 & Step 3 (`### Module Architecture`):
- Require that whenever the confirmed Plan removes, renames, or relocates an existing function, type, route, CLI flag, DOM selector, or `data-*` attribute/action identifier, read-only reconnaissance runs `tools.grep` for **each** removed or renamed literal/identifier across both production modules and test suites (not just one representative class name) and names **every** affected production file and consumer test file in `### Module Architecture`.

### 2. Consumer-Complete Slicing & Coupled-Target Gates in `TICKETS_SYSTEM_PROMPT` (`src/prompts/tickets.rs`)

In `## Workflow` Step 1 / `verification_gate` guidance:
- During read-only reconnaissance, verify with `tools.grep` that every production and test file referencing an identifier, selector, action, or test-suite label removed or renamed by the specification is assigned to a ticket's `scope_of_changes`.
- When a later ticket removes or renames symbols, selectors, or suite names inside a file `X` that another test target `Y` also exercises or inspects, include `Y` in that later ticket's `scope_of_changes` (if `Y` needs updating) and in that later ticket's focused `verification_gate` target list (e.g. `npx vitest run <file-X> <file-Y>` or `cargo test --test <target-x> --test <target-y>`), so an earlier ticket's passing gate cannot be invalidated silently by a later sibling ticket.

### 3. Orphaned Test-Consumer & Cross-Ticket Gate Audit in `TRIAGE_SYSTEM_PROMPT` (`src/prompts/triage.rs`)

In `## Workflow` Step 2 (`2. **Audit every draft ticket against what you found:**`):
- Distinguish **legitimate narrow gates** (a ticket leaving unrelated suites to the harness transition gate—still accepted as `ready-for-agent`) from **concrete broken-consumer omissions**:
  1. For every symbol, selector, attribute, route, or suite title that the specification or a draft ticket removes or renames, run `tools.grep` across the repository (including `tests/`).
  2. If a test file references a removed/renamed contract and **no** draft ticket in the set includes that test file in `scope_of_changes`, classify the responsible ticket as `needs-info` (or `ready-for-human` only if a product decision is missing; `needs-info` for draft-ticket scope/gate omission) naming the exact orphaned test file and line in `blocker_explanation` and `notes`.
  3. If an earlier ticket gates test file `Y` while a later ticket removes or renames content in file `X` that `Y` directly references, without re-verifying or updating `Y` in the later ticket, report that cross-ticket ordering omission with `file:line` evidence so the ticket pass repairs the slice boundaries before queue execution.

### 4. Prompt Contract Tests & Tracker Update

- Add caller-intent tests in `tests/prompt_contract.rs` (and unit tests in `src/prompts/triage.rs`) pinning:
  - `SPEC_SYSTEM_PROMPT`'s per-identifier `tools.grep` sweep across production and test files into `### Module Architecture`,
  - `TICKETS_SYSTEM_PROMPT`'s consumer coverage and coupled-test-target gate rule (while verifying `expand, migrate, contract` count stays `1` and forbidden phrases stay absent), and
  - `TRIAGE_SYSTEM_PROMPT` Step 2's orphaned test-consumer and cross-ticket gate-invalidation audit (while keeping narrow-gate acceptance and `TRIAGE_LEGACY_STEP_TWO_NEEDLES` intact).
- Mark `T53` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/prompts/spec.rs`
- `src/prompts/tickets.rs`
- `src/prompts/triage.rs`
- `tests/prompt_contract.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib prompts && cargo test --test prompt_contract && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
