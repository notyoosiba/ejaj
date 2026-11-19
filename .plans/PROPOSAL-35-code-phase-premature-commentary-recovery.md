# Proposal 35: `Phase::Code` Premature Commentary Turn Recovery (`src/loops/agent.rs`)

## Problem

During unattended `Phase::Code` execution (most visibly on `giga` retries in `hybrid` mode, e.g. `muse-ember-1.0` stopping at step 5 and step 27 with `"Several describe blocks are still missing closers — patching them in one pass."` and zero `tool_calls`), a model can emit a mid-run status narration reply without calling `bash`, `execute_script`, or `task_complete`:

1. **`premature_turn_continuation_instruction` already defines `Phase::Code`, but `is_premature_commentary_turn` excludes it (`src/loops/agent.rs:1336-1368`):**
   - `premature_turn_continuation_instruction(Phase::Code)` (`src/loops/agent.rs:1336-1338`) already returns `"The assistant reply above ended with status commentary without calling a tool. Do not reply with status commentary alone: continue working with `bash` or `execute_script`, or call `task_complete` once the verification gate exits 0."`.
   - However, `is_premature_commentary_turn` (`src/loops/agent.rs:1350-1368`) only returns `true` for `Phase::Code` when `message.commentary == true` (OpenAI Responses wire `"phase": "commentary"`). When an endpoint returns ordinary assistant text (`message.commentary == false`), `matches!(phase, Phase::Plan | Phase::Spec | Phase::Tickets | Phase::Triage | Phase::Review)` evaluates to `false` for `Phase::Code`.
2. **Immediate `Stop::TurnEnd` wastes retry attempts and leaves half-applied edits:**
   - On Attempt 1, a premature `Stop::TurnEnd` burns the single ticket retry early; on Attempt 2 (`retry_once`), it terminates the retry immediately and runs the final verification gate against unfinished work (`Ending::RetryExhausted` or accidental `Ending::GateAccepted` with skipped tracker cleanup).

---

## Guardrails for Existing `ejaj` Tests & Clippy Policy

- **Preserve single-turn `Stop::TurnEnd` unit tests when no tool has run (`src/loops/agent.rs:12107-12125`, `src/loops/code.rs`):**
  - Keep `ran_tool_in_invocation` required in `is_premature_commentary_turn` when `!message.commentary`, so canned 1-turn `reply(Some("nothing to do"), &[])` tests with `ran_tool_in_invocation == false` continue to return `Stop::TurnEnd` after 1 request.
  - Explicit wire `message.commentary == true` continues to recover even on step 1 (`src/loops/agent.rs:1355-1357, 12921-12954`).
- **Keep `Phase::Summary` and `Phase::Diagnose` excluded when `!message.commentary` (`src/loops/agent.rs:12961-12994`):**
  - `Phase::Summary` is a single-turn text pass, and `Phase::Diagnose` legitimately ends with a post-tool Markdown diagnosis (`Stop::TurnEnd`), so neither may be added to the `!message.commentary` `matches!(phase, ...)` list.
- **Preserve `MAX_COMMENTARY_CONTINUATIONS = 2` and per-tool-turn streak reset (`src/loops/agent.rs:80, 1093-1096, 1427-1435`):**
  - At most 2 consecutive commentary continuation prompts are appended without an intervening tool call; any assistant turn that carries `tool_calls` resets `consecutive_continuations` back to `0`.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Keep cognitive complexity `<= 15`, name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and never add automated tests for `TODO.md`.

---

## Proposed Design

### 1. Include `Phase::Code` in `is_premature_commentary_turn` (`src/loops/agent.rs:1350-1368`)

Update `is_premature_commentary_turn` so non-truncated, non-empty tool-free text replies in `Phase::Code` after `ran_tool_in_invocation == true` are recognized as mid-run commentary and receive `premature_turn_continuation_instruction(Phase::Code)`:

```rust
fn is_premature_commentary_turn(
    message: &Message,
    phase: Phase,
    ran_tool_in_invocation: bool,
) -> bool {
    if message.commentary {
        return true;
    }
    let has_text = message
        .content
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty());
    has_text
        && ran_tool_in_invocation
        && matches!(
            phase,
            Phase::Plan
                | Phase::Spec
                | Phase::Tickets
                | Phase::Triage
                | Phase::Review
                | Phase::Code
        )
}
```

### 2. Unit Test Coverage & Tracker Update

- Add caller-intent unit tests in `src/loops/agent.rs` verifying:
  - In `Phase::Code` (on both Chat Completions and Responses `responses_text` wires where `message.commentary == false`), when an invocation completes at least one tool call (`execute_script` or `bash`) and then emits non-empty status prose with no tool call, the loop appends the `Phase::Code` continuation prompt naming `task_complete` and continues in the same transcript so a subsequent `task_complete` resolves as `Stop::Complete`.
  - Consecutive tool-free status replies in `Phase::Code` stop with `Stop::TurnEnd` after `MAX_COMMENTARY_CONTINUATIONS` (`2`) continuation prompts, while an intervening tool call resets the streak so a later isolated status reply still recovers.
  - A step-1 tool-free reply in `Phase::Code` with `!message.commentary` (`ran_tool_in_invocation == false`) and an empty post-tool reply `reply(None, &[])` still stop immediately with `Stop::TurnEnd`.
- Mark `T50` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/loops/agent.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib loops::agent && cargo test --lib loops::code && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
