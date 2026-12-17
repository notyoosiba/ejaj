# Proposal 33: Adaptive Retained-Tail Shrinking During Tier 2 Compaction (`src/loops/agent.rs`)

## Problem

When a model issues multiple parallel tool calls inside single assistant steps (such as 3–4 parallel `execute_script` calls per turn during repository reconnaissance, each up to `TOOL_RESULT_BYTES = 16_384` bytes), `prepare_for_send` (`src/loops/agent.rs:1976-2032`) and `force_compact_on_overflow` (`src/loops/agent.rs:2436-2495`) can abort an otherwise healthy pass with `Stop::Failed(FailureKind::ContextGuard)`:

1. **Fixed 6-step tail assumes single-call steps (`src/loops/agent.rs:48, 2109-2128`):**
   - `retained_tail_start` unconditionally keeps `RETAINED_TOOL_STEPS = 6` assistant tool-call turns and every parallel tool result inside them uncompacted.
   - Six single-call steps fit comfortably under `TIER_TWO_CONTEXT_BYTES = 204_800` (`6 * 16 KiB = 96 KiB`), but six multi-call steps (e.g. 15–18 tool results) easily reach `240–300 KB` in `compacted[tail_start..]` alone.
2. **Tier 2 summarizes only `prefix_end..tail_start` and hard-fails if the 6-step tail exceeds 200 KiB (`src/loops/agent.rs:2013-2023, 2475-2483, 2500-2514`):**
   - `replacement_history` copies `compacted[tail_start..]` verbatim after `[HANDOVER SUMMARY]`, leaving `prepared.context_bytes` above `TIER_TWO_CONTEXT_BYTES` (e.g. `275,362 > 204,800`) and immediately returning `"the handover summary left the prepared context at ... bytes, over the 204800-byte Tier 2 watermark"`—even though the request is far below `TIER_ONE_CONTEXT_BYTES` (`409,600`) and `CONTEXT_GUARD_BYTES` (`4 MiB`).
   - Similarly, `force_compact_on_overflow` (`src/loops/agent.rs:2472-2474`) returns `Ok(None)` whenever `tail_start <= prefix_end` (`<= 6` steps total), even when those `<= 6` multi-call steps could be compacted and summarized by retaining fewer tail steps.

---

## Guardrails for Existing `ejaj` Tests & Clippy Policy

- **Preserve Tier 1 behavior byte-for-byte when 6 retained steps fit (`src/loops/agent.rs:6400-7600`):**
  - Keep `TIER_ONE_CONTEXT_BYTES = 400 * 1024`, `TIER_TWO_CONTEXT_BYTES = 200 * 1024`, `CONTEXT_GUARD_BYTES = 4 * 1024 * 1024`, and `RETAINED_TOOL_STEPS = 6` unchanged.
  - Whenever Tier 1 compaction with `RETAINED_TOOL_STEPS = 6` produces `prepared.context_bytes <= TIER_TWO_CONTEXT_BYTES` (or Tier 2 replacement with `RETAINED_TOOL_STEPS = 6` fits `<= TIER_TWO_CONTEXT_BYTES`), keep all 6 newest complete tool-call steps and their `reasoning_content` byte-identical.
- **Send at most one handover-summary request per compaction and preserve `LoopTelemetry` semantics (`src/loops/agent.rs:10425-10579`):**
  - Never issue multiple LLM summary calls for a single compaction.
  - Preserve `tier1_compactions`, `tier2_summaries_accepted`, `tier2_summary_failures`, and `overflow_compaction_recoveries` invariants.
  - Keep the post-summary `> TIER_TWO_CONTEXT_BYTES` context-guard error when **even `0` retained tail steps** (`pinned_prefix + summary` alone) exceed `TIER_TWO_CONTEXT_BYTES` (`src/loops/agent.rs:8284-8300`).
  - In `when_validating_summary_given_accepted_or_rejected_replies_then_counts_the_final_validation_result` (`src/loops/agent.rs:10550-10579`), update the third sub-case (which asserts `tier2_summaries_accepted == 1` when the post-summary size guard rejects the replacement) to use an unshrinkable oversized pinned prefix (such as `Message::system("x".repeat(TIER_ONE_CONTEXT_BYTES + 1))` plus a compactable tool step) so `history_with_oversized_retained_tail` (`src/loops/agent.rs:3043-3055`) can exercise adaptive tail recovery instead.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Extract focused helpers so every function in `src/loops/agent.rs` stays at cognitive complexity `<= 15`.
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. Parameterize Tail Retention Count (`src/loops/agent.rs:2043-2128`)

1. Add `fn retained_tail_start_for(messages: &[Message], retained_steps: usize) -> usize`:
   - When `retained_steps == 0`, return `messages.len()`.
   - Otherwise, collect assistant tool-call message indices; return `steps[steps.len() - retained_steps]` when `steps.len() > retained_steps`, or `steps.first().copied().unwrap_or(messages.len())`.
   - Keep `retained_tail_start(messages)` delegating to `retained_tail_start_for(messages, RETAINED_TOOL_STEPS)`.
2. Add `fn compact_history_retaining(messages: &[Message], retained_steps: usize) -> Result<CompactedHistory, String>` and keep `compact_history(messages)` delegating to `compact_history_retaining(messages, RETAINED_TOOL_STEPS)`.

### 2. Adaptive Pre-Summary and Post-Summary Tail Shrinking (`src/loops/agent.rs:1976-2032, 2436-2514`)

Share a small helper between `prepare_for_send` (when `prepared.context_bytes > TIER_TWO_CONTEXT_BYTES`) and `force_compact_on_overflow` (when `needs_summary` is `true`):

1. **Pre-summary tail selection (`select_pre_summary_compaction`, so dropped tail steps enter the summarized middle):**
   - Walk `retained_steps` downward `(0..=RETAINED_TOOL_STEPS).rev()` (`6, 5, 4, 3, 2, 1, 0`).
   - Pick the largest `retained_steps` whose `compact_history_retaining(messages, retained_steps)?` has `tail_start > prefix_end` and whose probe replacement (`replacement_history(&compacted, prefix_end, tail_start, Message::assistant(HANDOVER_SUMMARY_MARKER))?`) prepares to `context_bytes <= TIER_TWO_CONTEXT_BYTES`; if none fits (including when `messages.len() == prefix_end`, such as an oversized pinned prefix with zero post-prefix turns), fall back to `retained_steps = 0`.
   - Preserve the existing reactive vs. proactive boundary on empty post-prefix transcripts: in `force_compact_on_overflow`, return `Ok(None)` when `messages.len() <= prefix_end`; in `prepare_for_send`, still run the single `request_handover_summary` call before the post-summary `TIER_TWO_CONTEXT_BYTES` guard (`src/loops/agent.rs:8284-8300`).
2. **One summary call + post-summary tail fallback (`shrink_post_summary_replacement`):**
   - Call `request_handover_summary(&compacted, config, phase, provider, telemetry)?` once.
   - Build `replacement_history(&compacted, prefix_end, tail_start, summary.clone())?` and measure `provider.prepare(&replaced, phase)`.
   - If the actual `summary` length pushes `prepared.context_bytes > TIER_TWO_CONTEXT_BYTES` while `retained_steps > 0`, step `retained_steps` down toward `0`, rebuilding `compact_history_retaining(messages, retained_steps)?` and `replacement_history(..., summary.clone())?` until `prepared.context_bytes <= TIER_TWO_CONTEXT_BYTES`.
   - If `prepared.context_bytes > TIER_TWO_CONTEXT_BYTES` even at `retained_steps == 0`, return the existing `"the handover summary left the prepared context at {} bytes, over the {TIER_TWO_CONTEXT_BYTES}-byte Tier 2 watermark"` error; also keep `fits_hard_body_guard` enforced.

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/loops/agent.rs` verifying:
  - Parallel multi-call steps (e.g. 6 steps each carrying 3 × 16 KiB `execute_script` results, totaling ~288 KiB in the 6-step tail) shrink `retained_steps` below 6, include the stubbed older tail steps in the single `request_handover_summary` call, keep complete tool-call/result pairing on the remaining newest steps, and succeed under `TIER_TWO_CONTEXT_BYTES`.
  - Even a single step whose parallel tool results exceed `TIER_TWO_CONTEXT_BYTES` shrinks to `0` retained steps, summarizes cleanly, and succeeds when `pinned_prefix + summary <= TIER_TWO_CONTEXT_BYTES`.
  - Reactive `force_compact_on_overflow` recovers a `<= 6`-step multi-call transcript on HTTP 400 `context_length_exceeded` by shrinking `retained_steps` and summarizing.
  - An oversized pinned prefix still fails the post-summary `TIER_TWO_CONTEXT_BYTES` guard with `tier2_summaries_accepted == 1` and zero ordinary follow-up sends.
- Mark `T38` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/loops/agent.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib loops::agent && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
