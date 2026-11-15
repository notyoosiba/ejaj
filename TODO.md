# TODO

## Task DAG

```text
[T38] ──▶ [T39] ──▶ [T40] ──▶ [T43] ──┐
      └──▶ [T41] ──▶ [T42] ───────────┴──▶ [T44] ──▶ [T45] ──▶ [T46] ──▶ [T47] ──▶ [T48] ──▶ [T49]
```

## Status

| ID | Status | Depends On | Task |
| --- | --- | --- | --- |
| `T38` | `[x]` | — | [Proposal 33: Adaptive retained-tail shrinking during Tier 2 compaction](./.plans/PROPOSAL-33-adaptive-compaction-retained-tail.md) |
| `T39` | `[x]` | `T38` | [Proposal 20A: `Phase::Diagnose` read-only tool surface and provider routing](./.plans/PROPOSAL-20A-diagnose-phase-and-routing.md) |
| `T40` | `[x]` | `T39` | [Proposal 20B: Scoped explicit-`.ejaj` discovery and search in `execute_script`](./.plans/PROPOSAL-20B-scoped-ejaj-script-discovery.md) |
| `T41` | `[ ]` | `T38` | [Proposal 20C: Diagnostic target resolution and single-session digest](./.plans/PROPOSAL-20C-session-diagnostic-digest.md) |
| `T42` | `[ ]` | `T41` | [Proposal 20D: Multi-session corpus diagnostic digest](./.plans/PROPOSAL-20D-corpus-diagnostic-digest.md) |
| `T43` | `[ ]` | `T40` | [Proposal 20E: Diagnostic system prompt and read-only session loop](./.plans/PROPOSAL-20E-diagnose-prompt-and-session.md) |
| `T44` | `[ ]` | `T42`, `T43` | [Proposal 20F: Interactive read-only `ejaj --diagnose [path]` CLI and `diagnose>> ` REPL](./.plans/PROPOSAL-20F-diagnose-cli-and-repl.md) |
| `T45` | `[ ]` | `T44` | [Proposal 34A: OpenAI Decisions (`POST /v1/decisions`) wire module and `DecisionHandle`](./.plans/PROPOSAL-34A-decisions-wire-format.md) |
| `T46` | `[ ]` | `T45` | [Proposal 34B: Optional `LLM_JEFF_*` configuration and parallel batch `DecisionRunner`](./.plans/PROPOSAL-34B-jeff-config-and-batch-runner.md) |
| `T47` | `[ ]` | `T46` | [Proposal 34C: Synchronous batch `tools.decide` and guardrails in `execute_script`](./.plans/PROPOSAL-34C-script-decide-tool.md) |
| `T48` | `[ ]` | `T47` | [Proposal 34D: Agent-loop `DecisionHandle` dispatch and dynamic `jeff` guidance](./.plans/PROPOSAL-34D-agent-loop-jeff-wiring.md) |
| `T49` | `[ ]` | `T48` | [Proposal 34E: Optional `Jeff` semantic corpus pre-triage in `ejaj --diagnose`](./.plans/PROPOSAL-34E-jeff-corpus-triage-digest.md) |
