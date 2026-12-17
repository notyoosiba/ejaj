# Review: Proposal 39 — needs-info clarification

## What changed by area

- **Production behaviour (already in tree):** `src/triage.rs` renders the
  concise blocked report; `src/pipeline.rs` runs the clarification turn after
  `finalize_run` and carries its elapsed time into the resumed run;
  `src/prompts/plan.rs` builds the clarification kickoff;
  `src/loops/agent.rs` rejects an unwarranted `finish_plan` in
  clarification mode; and `src/loops/plan.rs` reports `Asked`,
  `Unanswered`, or `Failed` from `ask_clarification_in`.
- **Hybrid test:** `tests/hybrid_pipeline.rs` adds
  `when_triaging_given_needs_info_stop_in_hybrid_mode_then_routes_clarification_to_giga`
  and helper `clarification_request_index`, asserting the clarification
  request follows triage and routes to the giga provider.
- **Metrics tests:** `tests/support/metrics_lifecycle_tests.rs` adds
  `ClarificationDelayTransport`, `clarification_metrics_setup`, and the two
  lifecycle tests `when_needs_info_run_stops_given_clarifying_question_then_stopped_metrics_exclude_clarification_time`
  and `when_plan_resumes_given_clarification_question_then_resumed_metrics_keep_plan_interval_within_run`.
  The prerequisite test additions were also rustfmt-normalized (whitespace
  only, no logic change).
- **Tracker:** `TODO.md` marks `T01` `[x]`, records the two finished tests
  under `Done`, and drops the completed pending bullets, empty `Pending`
  heading, and stale unchecked sentence. This report is standalone and adds no
  tracker structure.

## Verification evidence observed at run time

Run before the tracker and report edits, after the formatting normalization:

- `cargo test` — exit 0; 1,781 tests passed, 0 failed across 11 targets:
  1,348 lib unit tests; 19 main unit tests; 27 `config_cli`; 2 `guidance`;
  6 `http_transport`; 13 `hybrid_pipeline`; 286 `pipeline` (including
  `metrics_lifecycle_tests` and `retry_tests`); 64 `prompt_contract`;
  5 `secret_guard`; 11 `test_titles`; 0 doc-tests.
- `cargo clippy --all-targets -- -D warnings` — exit 0, warning-free.
- `cargo fmt --all --check` — exit 0.
- Initial full verification exposed rustfmt drift in
  `tests/support/metrics_lifecycle_tests.rs` at three added locations; the
  full verification above was observed passing after `cargo fmt --all`.
- Verification gate after tracker and report edits: exact command exited 0;
  13 `hybrid_pipeline` and 286 `pipeline` tests passed, the report exists, and
  the `T01` `[x]` grep matched.

## Gaps found

- The initial format check failed on prerequisite formatting drift; resolved
  with a whitespace-only `cargo fmt --all`.
- No automated test asserts `TODO.md` text, so no test assertion needed
  removal.
- No remaining functional gaps were observed in the clarification flow during
  the verification run.

## Residual risks

- The metrics tests use a 250 ms transport delay with wall-clock thresholds, so
  they may be sensitive to scheduler stalls or heavily loaded CI hosts.
- The hybrid routing assertions depend on the scripted five-request sequence;
  any added production phase request would require updating the script and
  count expectations.
- All provider behaviour is verified through the deterministic scripted
  transport rather than live endpoints.
