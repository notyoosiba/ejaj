//! Public contract for the plan and specification agents' prompts.
//!
//! Each agent reaches the model only through its exported `ejaj::prompts`
//! constant, so these contracts observe those public seams instead of any
//! private helper. The assertions pin the repository-first interview rules, the
//! question frontier, the handoff rules, the specification architecture and
//! testing policy, and the existing templates with known literal text.

use ejaj::prompts::{
    CLARIFICATION_KICKOFF_MARKER, DIAGNOSE_SYSTEM_PROMPT, PLAN_SYSTEM_PROMPT, SPEC_KICKOFF_PROMPT,
    SPEC_SYSTEM_PROMPT, SUMMARY_SYSTEM_PROMPT, TICKETS_SYSTEM_PROMPT, TRIAGE_KICKOFF_PROMPT,
    TRIAGE_SYSTEM_PROMPT, clarification_kickoff,
};
use ejaj::tickets::{Ticket, TicketSet};
use ejaj::triage::{AgentBrief, TriageCategory, TriageReport, TriageState, TriageTicket};

/// The opening sentence every existing plan-prompt consumer already relies on.
const OPENING_MARKER: &str =
    "Interview the user to align on core architectural and product direction.";

/// The plan-template headings the harness parses back into a plan, in order.
const PLAN_TEMPLATE_HEADINGS: &[&str] = &[
    "# <the goal in one line>",
    "## 1. Decisions",
    "## 2. Defaults Chosen",
    "## 3. Constraints",
    "## 4. Open Questions",
];

/// Assert every known literal instruction is present in the exported prompt.
fn assert_plan_prompt_contains(needles: &[&str]) {
    for needle in needles {
        assert!(
            PLAN_SYSTEM_PROMPT.contains(needle),
            "PLAN_SYSTEM_PROMPT must contain `{needle}`"
        );
    }
}

/// Assert every required plan-template heading appears exactly once and in the
/// order the plan harness requires.
fn assert_template_headings_in_order() {
    let mut previous_end = 0usize;
    for heading in PLAN_TEMPLATE_HEADINGS {
        let occurrences = PLAN_SYSTEM_PROMPT.matches(heading).count();
        assert_eq!(
            occurrences, 1,
            "PLAN_SYSTEM_PROMPT must render `{heading}` exactly once"
        );
        let start = PLAN_SYSTEM_PROMPT
            .find(heading)
            .unwrap_or_else(|| panic!("PLAN_SYSTEM_PROMPT must contain `{heading}`"));
        assert!(
            start >= previous_end,
            "PLAN_SYSTEM_PROMPT must order `{heading}` after the heading before it"
        );
        previous_end = start + heading.len();
    }
}

/// Core entry-point behavior: a code-related request starts with read-only
/// repository facts, the guidance files, the links they carry, the behaviour
/// that exists today, and a short summary before the first question.
#[test]
fn when_starting_given_code_related_request_then_plan_prompt_requires_repository_facts_before_questions()
 {
    assert_plan_prompt_contains(&[
        "For a code-related request",
        "complete read-only repository reconnaissance before you ask your first question",
        "read `AGENTS.md` and `README.md` when present",
        "follow the relevant repository links they contain",
        "check how the affected behaviour works today before proposing a design",
        "brief (1 to 3 sentence) pre-question summary",
        "restate the user's goal",
        "the relevant current behaviour you found in the repository",
        "any discovered constraint or simpler path",
    ]);
}

/// Edge-case table across the prerequisite frontier: a blocking question is
/// never silently dropped, one currently answerable critical question is
/// allowed, the round stays within the 1-3 bound, and a dependent question is
/// deferred until its prerequisite is settled.
#[test]
fn when_asking_given_unsettled_prerequisite_then_plan_prompt_defers_dependent_questions() {
    assert_plan_prompt_contains(&[
        "The **frontier** contains only unsettled decisions that block immediate work and that the user can answer now",
        "never leave a blocking question unasked merely because a question does not seem needed",
        "ask the one critical question when exactly one currently answerable blocking decision remains",
        "Keep each round short (1 to 3 critical questions maximum)",
        "Never ask a dependent question in the same round as the unsettled prerequisite it depends on",
        "defer that question until the prerequisite is settled",
    ]);
}

/// Contract and invariant check: a settled choice is written by its meaning,
/// automated testing is limited to executable source code, tests are never
/// requested for prose content, obsolete markdown or tracker assertions are
/// removed instead of refreshed, and the template headings stay ordered.
#[test]
fn when_handing_off_given_settled_plan_choices_then_prompt_requires_substantive_choices_and_source_only_tests()
 {
    assert_plan_prompt_contains(&[
        "State each settled choice directly by its meaning",
        "never refer to an interview option letter",
        "Automated tests apply only to executable source code",
        "Never request, plan, or record a test for documentation, markdown, or tracker text",
        "Remove obsolete tests that assert markdown or tracker text or checklist status rather than refreshing them",
    ]);
    assert_template_headings_in_order();
}

/// Contract and invariant check: before offering design options the plan
/// prompt checks whether the requested behaviour or a close equivalent already
/// exists, and when it does, the first round cites the existing module and its
/// path and asks whether to reuse, extend or replace it.
#[test]
fn when_proposing_given_existing_behavior_then_plan_prompt_requires_reuse_extend_or_replace() {
    assert_plan_prompt_contains(&[
        "Before you offer design options",
        "check whether the requested behaviour or a close equivalent already exists in the repository",
        "cite the existing module and its path",
        "ask whether to reuse it, extend it or replace it",
    ]);
}

/// Core entry-point behavior and malformed-input boundary: a request that
/// references a repository task, tracker, or proposal document is fast-tracked
/// only when reconnaissance confirms it against the live code. The documented
/// target module, modification approach, and constraints count as settled, and
/// the agent hands off with `finish_plan` in Turn 1 without asking `Q1`. A
/// missing or uninspectable fact, a contradiction, an unstated blocking
/// prerequisite, or task-selection ambiguity stays unsettled and becomes a
/// question instead of a handoff that depends on it.
#[test]
fn when_starting_given_preplanned_task_then_plan_prompt_treats_documented_choices_as_settled_and_hands_off()
 {
    assert_plan_prompt_contains(&[
        "For a code-related request",
        "complete that reconnaissance for every code-related request, including one that references no task document",
        "such as `TODO.md`, `.plan/`, or `.plans/`",
        "inspect that document and the target modules it names during reconnaissance",
        "treat the concrete design choices, target paths, and integration mode it specifies as decisions the user has already settled",
        "unless they contradict the live codebase",
        "never ask the user to re-confirm an integration choice that the request or the referenced plan already specifies and the codebase supports",
        "When the request or a referenced task, tracker, or proposal file already specifies the target module, how to extend or modify it, and the constraints to honour",
        "read-only reconnaissance finds no contradiction with the repository",
        "call `finish_plan` in that first turn without asking `Q1`",
        "a missing or uninspectable referenced fact",
        "a concrete mismatch with the live code",
        "an unstated blocking prerequisite",
        "uncertainty about which task is intended",
        "is not settled",
        "Ask the user about that blocker and wait",
        "ask whether to reuse it, extend it or replace it whenever the request or the referenced document has not already settled that choice",
        "The **frontier** contains only unsettled decisions that block immediate work and that the user can answer now",
        "A genuinely unresolved blocking decision is never silently treated as settled",
    ]);
}

/// Core entry-point behavior: when the user asks to implement the next item or
/// an unnamed tracker item, the plan agent picks the first dependency-ready
/// unchecked item in document order (even across parallel branches), follows
/// its linked proposal, and asks only meaningful trade-off questions rather
/// than rubber-stamp confirmations.
#[test]
fn when_starting_given_next_tracker_item_request_then_plan_prompt_selects_first_ready_item_without_rubber_stamp_question()
 {
    assert_plan_prompt_contains(&[
        "When the user asks to implement the next item or an unnamed item",
        "select the first unchecked item in document order whose listed dependencies are already satisfied",
        "even when parallel branches also have ready items",
        "follow the task or proposal link on that selected item",
        "without asking whether to implement it or which ready item to pick",
        "never parallel ready items when the user asked for the next or unnamed item",
        "Every question you ask must resolve a meaningful architectural, product, or behavioural trade-off",
        "never ask obvious or rubber-stamp confirmation questions",
    ]);
}

/// Core entry-point behavior: a settled choice is digested into the Plan's own
/// prose, a task-document path never becomes a requirement pointer, verification
/// shell commands stay out of the Plan, and a task or tracker file is inspected
/// only as needed to modify the exact path the task requires, matching that
/// file's current structure.
#[test]
fn when_planning_given_task_choices_are_settled_then_plan_is_self_contained() {
    assert_plan_prompt_contains(&[
        "Carry every settled choice into the Plan itself",
        "write the agreed behaviour, defaults and constraints in the Plan's own prose",
        "A task-document path is never a requirement pointer",
        "never write a decision, a default, a constraint or an open question as `see <path>`",
        "never defer a requirement to a task or tracker document the spec agent must open",
        "never copy verification shell commands (`cargo test ...`, `cargo clippy ...`, `npm test`, or a similar terminal chain) into the Plan",
        "Inspect a task or tracker file only as far as the task requires",
        "when the task explicitly requires modifying an exact task or tracker path, inspect that exact path and match its current structure",
        "never widen that inspection to a sibling task or proposal document the task does not name",
    ]);
}

/// Regression: the existing opening marker, focused-round mechanics, terminal
/// handoff, and ordered template headings remain intact.
#[test]
fn when_preserving_given_existing_plan_prompt_contract_then_opening_marker_and_template_remain() {
    assert!(
        PLAN_SYSTEM_PROMPT.starts_with(OPENING_MARKER),
        "PLAN_SYSTEM_PROMPT must keep its opening marker"
    );
    assert_plan_prompt_contains(&[
        "Work in focused **rounds**",
        "Wait for the user's response before proceeding.",
        "call the `finish_plan` tool immediately",
    ]);
    assert_template_headings_in_order();
}

/// The working-tree inspection bullet the plan agent relies on after an
/// incomplete in-process run left uncommitted changes behind.
const PLAN_DIFF_INSPECTION_BULLET: &str = "- To inspect uncommitted working-tree changes left by an incomplete in-process run, use: `tools.diff()`";

/// Core entry-point behavior: an incomplete in-process run leaves uncommitted
/// working-tree changes, so the read-only inspection list documents
/// `tools.diff()` right after `tools.read` and before the one-script
/// preference. The three existing inspection entries, the opening marker and
/// the ordered template headings stay verbatim; the prompt is static text, so
/// an empty or clean working tree changes no instruction.
#[test]
fn when_inspecting_given_incomplete_run_then_plan_prompt_documents_working_tree_diff() {
    assert_plan_prompt_contains(&[
        "- To list or find files, use: `tools.list(glob?)`",
        "- To search file contents, use: `tools.grep(pattern, glob?)`",
        "- To read files or 1-based inclusive line slices, use: `tools.read(path, startLine?, endLine?)`",
        PLAN_DIFF_INSPECTION_BULLET,
    ]);
    assert!(
        PLAN_SYSTEM_PROMPT.contains(
            "- To read files or 1-based inclusive line slices, use: `tools.read(path, startLine?, endLine?)`\n- To inspect uncommitted working-tree changes left by an incomplete in-process run, use: `tools.diff()`\n- Prefer one script that gathers the facts you need over many separate calls."
        ),
        "PLAN_SYSTEM_PROMPT must document `tools.diff()` immediately after the `tools.read` bullet and before the one-script preference"
    );
    assert!(
        PLAN_SYSTEM_PROMPT.starts_with(OPENING_MARKER),
        "PLAN_SYSTEM_PROMPT must keep its opening marker while documenting the working-tree diff"
    );
    assert_template_headings_in_order();
}

/// The dirty-tree reconnaissance bullet the plan prompt must append to its
/// findings-facts inspection list after the unresolved-fact bullet.
const PLAN_DIRTY_TREE_RECONNAISSANCE_BULLET: &str = "- When uncommitted changes are present, also check the working-tree diff and the scoped diff of each affected path with tools.diff(path?) before proposing a design.";

/// The plan prompt's findings-facts bullet list exactly as pinned: the four
/// pre-existing inspection entries, the unscoped working-tree diff bullet, the
/// one-script preference, the read-only, root-confinement and unresolved-fact
/// bullets, and the appended dirty-tree reconnaissance bullet that closes the
/// list immediately before the downstream-retry section.
const PINNED_PLAN_FINDINGS_FACTS_BULLETS: &str = "\
- To list or find files, use: `tools.list(glob?)`
- To search file contents, use: `tools.grep(pattern, glob?)`
- To read files or 1-based inclusive line slices, use: `tools.read(path, startLine?, endLine?)`
- To inspect uncommitted working-tree changes left by an incomplete in-process run, use: `tools.diff()`
- Prefer one script that gathers the facts you need over many separate calls. Return a value or log with `console.log`.
- Read-only inspection only: never create, overwrite or delete a file. Every change belongs to the code agent, which starts once the spec agent has turned your plan into a technical specification.
- Never inspect outside the project root, and never inspect `target/` or `.git/`.
- If a fact cannot be resolved from the repository, ask the user directly.
- When uncommitted changes are present, also check the working-tree diff and the scoped diff of each affected path with tools.diff(path?) before proposing a design.

Downstream retry recovery.";

/// Core entry-point behavior: when the working tree has uncommitted changes,
/// the plan prompt requires checking the working-tree diff and the scoped diff
/// of each affected path before the agent proposes a design.
#[test]
fn when_plan_prompt_given_dirty_tree_then_requires_scoped_diff_of_affected_paths() {
    assert_plan_prompt_contains(&[PLAN_DIRTY_TREE_RECONNAISSANCE_BULLET, "tools.diff(path?)"]);
    assert!(
        PLAN_SYSTEM_PROMPT.contains(
            "- If a fact cannot be resolved from the repository, ask the user directly.\n- When uncommitted changes are present, also check the working-tree diff and the scoped diff of each affected path with tools.diff(path?) before proposing a design."
        ),
        "the dirty-tree reconnaissance bullet must be appended directly after the unresolved-fact bullet"
    );
}

/// Contract and invariant check: appending the dirty-tree reconnaissance
/// bullet leaves every previously pinned findings-facts bullet byte-identical,
/// including the unscoped working-tree diff bullet and its adjacency to the
/// one-script preference.
#[test]
fn when_plan_prompt_given_existing_inspection_list_then_preserves_pinned_bullets_and_adjacency() {
    assert!(
        PLAN_SYSTEM_PROMPT.contains(PINNED_PLAN_FINDINGS_FACTS_BULLETS),
        "PLAN_SYSTEM_PROMPT must preserve the pinned findings-facts bullet list byte for byte, including the appended dirty-tree reconnaissance bullet"
    );
    assert!(
        PLAN_SYSTEM_PROMPT.contains(
            "- To inspect uncommitted working-tree changes left by an incomplete in-process run, use: `tools.diff()`\n- Prefer one script that gathers the facts you need over many separate calls."
        ),
        "the unscoped working-tree diff bullet must stay immediately before the one-script preference"
    );
    assert_plan_prompt_contains(&[PLAN_DIFF_INSPECTION_BULLET]);
}

/// The plan-prompt section that recovers from an in-memory downstream retry.
/// Each entry is a literal instruction the plan agent must carry: the marker
/// and where it sits, the active agreed plan, the reported stop reason, the
/// user's reply as blocker resolution rather than a replacement goal, scope
/// preservation unless the user narrows or replaces the goal, live-repository
/// inspection through `tools.diff()` for uncommitted changes and the affected
/// modules, preserving valid work already present, revising the plan, and the
/// immediate handoff. A clean working tree still satisfies the same static
/// instruction, and an explicit narrowing or replacement is the one exception.
const RECOVERY_INSTRUCTIONS: &[&str] = &[
    "Downstream retry recovery.",
    "When the prior assistant turn ends with the downstream retry marker `[DOWNSTREAM RETRY]`, the markdown above that marker is the active agreed plan from the previous pass in the same session.",
    "The `phase:` and `outcome:` lines in the marker report why that pass stopped.",
    "Treat the user's reply as resolving the reported downstream blocker against that active plan, not as a standalone replacement goal.",
    "Preserve every unaffected decision, default, and constraint from the active plan unless the user explicitly asks to remove, replace, or narrow the overall goal.",
    "Before you ask a question or hand off a plan, inspect the live repository with the read-only inspection tools, including `tools.diff()`, to check uncommitted working-tree changes and the affected source modules",
    "preserve valid work already present",
    "revise the plan to resolve the downstream blocker",
    "Call `finish_plan` immediately when no genuinely blocking human question remains.",
];

/// Core entry-point behavior and contract check for a downstream retry: the
/// marker and the plan above it stay authoritative, the reply resolves the
/// reported blocker instead of replacing the goal, unaffected scope survives
/// unless the user narrows or replaces it, and the agent inspects the live
/// repository -- including `tools.diff()` -- and keeps valid work before it
/// either asks one genuinely blocking question or hands the revised plan off
/// immediately. The opening marker and the ordered template headings still
/// hold, and the ticket-01 `tools.diff()` bullet is still documented.
#[test]
fn when_recovering_given_downstream_retry_then_plan_prompt_preserves_active_plan_scope() {
    assert_plan_prompt_contains(RECOVERY_INSTRUCTIONS);
    assert_plan_prompt_contains(&[PLAN_DIFF_INSPECTION_BULLET]);
    assert!(
        PLAN_SYSTEM_PROMPT.starts_with(OPENING_MARKER),
        "PLAN_SYSTEM_PROMPT must keep its opening marker after the recovery section"
    );
    assert_template_headings_in_order();

    let finding_facts_paragraph = PLAN_SYSTEM_PROMPT
        .find("- If a fact cannot be resolved from the repository, ask the user directly.")
        .expect("PLAN_SYSTEM_PROMPT must keep the finding-facts inspection paragraph");
    let recovery = PLAN_SYSTEM_PROMPT
        .find("Downstream retry recovery.")
        .expect("PLAN_SYSTEM_PROMPT must state the recovery section");
    let not_prolonging = PLAN_SYSTEM_PROMPT
        .find("Do not prolong the interview.")
        .expect("PLAN_SYSTEM_PROMPT must keep the terminal handoff paragraph");
    assert!(
        finding_facts_paragraph < recovery && recovery < not_prolonging,
        "the recovery section must follow the finding-facts paragraph and precede the no-prolonging paragraph"
    );

    let section = &PLAN_SYSTEM_PROMPT[recovery..not_prolonging];
    assert!(
        section.contains(
            "unless the user explicitly asks to remove, replace, or narrow the overall goal"
        ),
        "the recovery section must state the only scope-reduction exception: an explicit request to remove, replace, or narrow the overall goal"
    );
    assert!(
        !section.contains("if the working tree is dirty"),
        "the live-inspection instruction must hold for a clean working tree with no valid work to preserve as well, not only a dirty one"
    );
}

/// The two run-artifact prohibitions that close the recovery section: retry
/// state is recovered in memory only, never from a recorded run artifact and
/// never by persisting or reconstructing it across process restarts.
const RUN_ARTIFACT_PROHIBITIONS: &[&str] = &[
    "Never list, grep, read, or otherwise rely on run-artifact records to recover retry state",
    "never persist or reconstruct retry state across process restarts",
];

/// Contract and invariant check at the unauthorized/forbidden boundary: a
/// downstream retry is recovered from the marker and the plan above it in the
/// same session, so the prompt forbids recovering retry state from run-artifact
/// records and forbids persisting or reconstructing it across process restarts.
/// Run-artifact records are named only as a prohibited record class: the prompt
/// never names the `.ejaj` path, so no readable source is offered. The opening
/// marker and the ordered template headings still hold, and the prohibitions
/// close the recovery section right after the immediate handoff sentence.
#[test]
fn when_recovering_given_run_artifact_records_then_plan_prompt_prohibits_recovery_from_records() {
    assert_plan_prompt_contains(RUN_ARTIFACT_PROHIBITIONS);
    assert!(
        !PLAN_SYSTEM_PROMPT.contains(".ejaj"),
        "PLAN_SYSTEM_PROMPT must name run-artifact records only as a prohibited record class, never the `.ejaj` path"
    );
    assert!(
        PLAN_SYSTEM_PROMPT.starts_with(OPENING_MARKER),
        "PLAN_SYSTEM_PROMPT must keep its opening marker while prohibiting run-artifact recovery"
    );
    assert_template_headings_in_order();

    let immediate_handoff = PLAN_SYSTEM_PROMPT
        .find("Call `finish_plan` immediately when no genuinely blocking human question remains.")
        .expect(
            "PLAN_SYSTEM_PROMPT must keep the immediate handoff sentence in the recovery section",
        );
    let prohibition = PLAN_SYSTEM_PROMPT
        .find(
            "Never list, grep, read, or otherwise rely on run-artifact records to recover retry state, and never persist or reconstruct retry state across process restarts.",
        )
        .expect("PLAN_SYSTEM_PROMPT must state the run-artifact prohibitions");
    let not_prolonging = PLAN_SYSTEM_PROMPT
        .find("Do not prolong the interview.")
        .expect("PLAN_SYSTEM_PROMPT must keep the terminal handoff paragraph");
    assert!(
        immediate_handoff < prohibition && prohibition < not_prolonging,
        "the run-artifact prohibitions must close the recovery section immediately after the immediate handoff sentence and before the no-prolonging paragraph"
    );
}

/// Empty/zero boundary: with no blocking decision left, the prompt permits
/// completion without asking a question, and the exported constant is not
/// empty.
#[test]
fn when_completing_given_no_blocking_decision_then_plan_prompt_allows_no_question() {
    assert!(
        !PLAN_SYSTEM_PROMPT.is_empty(),
        "the exported plan prompt must not be empty"
    );
    assert_plan_prompt_contains(&[
        "The moment no genuinely blocking decision remains, call the `finish_plan` tool immediately",
        "do not summarize the plan first",
    ]);
}

/// Minimum valid boundary: with exactly one currently answerable blocker, one
/// critical question is a valid round.
#[test]
fn when_asking_given_one_answerable_blocker_then_plan_prompt_allows_one_critical_question() {
    assert_plan_prompt_contains(&[
        "ask the one critical question when exactly one currently answerable blocking decision remains",
        "1 to 3 critical questions maximum",
    ]);
}

/// Maximum limit boundary: a round never exceeds three critical questions.
#[test]
fn when_asking_given_maximum_round_then_plan_prompt_caps_questions_at_three() {
    assert_plan_prompt_contains(&["Keep each round short (1 to 3 critical questions maximum)"]);
    assert!(
        !PLAN_SYSTEM_PROMPT.contains("1 to 4 critical questions"),
        "PLAN_SYSTEM_PROMPT must not widen the round beyond three questions"
    );
}

/// Malformed/invalid payload boundary: the plan prompt is compile-time static
/// text, so there is no payload to validate; the existing marker and template
/// are still verified.
#[test]
fn when_preserving_given_static_plan_prompt_then_marker_and_template_are_verified() {
    assert!(
        PLAN_SYSTEM_PROMPT.starts_with(OPENING_MARKER),
        "the static plan prompt must keep its opening marker"
    );
    assert_template_headings_in_order();
}

/// Unauthorized/forbidden boundary: the plan prompt is static text that
/// implements no authorization boundary, so this contract only proves that no
/// access-control instruction is asserted as behavior.
#[test]
fn when_reviewing_given_prompt_without_access_control_then_no_authorization_behavior_is_asserted() {
    let prompt = PLAN_SYSTEM_PROMPT.to_ascii_lowercase();
    for forbidden in [
        "authorization header",
        "access control",
        "permission check",
        "authenticate",
    ] {
        assert!(
            !prompt.contains(forbidden),
            "the plan prompt must not define an authorization boundary: `{forbidden}`"
        );
    }
}

/// The opening sentence the specification pass already relies on.
const SPEC_OPENING_MARKER: &str =
    "Convert the upstream plan into a technical specification without prompting the user.";

/// The kickoff sentence the specification pass already relies on.
const SPEC_KICKOFF_MARKER: &str =
    "The user has confirmed the design; the plan is reproduced below.";

/// The specification-template headings the harness parses back into a
/// specification, in order. Section 7 and its subsections stay last.
const SPEC_TEMPLATE_HEADINGS: &[&str] = &[
    "# <the feature name in one line>",
    "## 1. Problem Statement",
    "## 2. Solution Overview",
    "## 3. User Stories & Acceptance Criteria",
    "## 4. Implementation Decisions",
    "### Module Architecture",
    "### Data Models & Contracts",
    "### ADR Compliance",
    "## 5. Testing Decisions & Seams",
    "### Test Seams",
    "### Coverage Strategy",
    "### Prior Art",
    "## 6. Out of Scope",
    "## 7. Deferred Items & Operational Risks",
    "### Operational Risks",
    "### Follow-Up Work",
];

/// Assert every known literal instruction is present in the exported
/// specification prompt.
fn assert_spec_prompt_contains(needles: &[&str]) {
    for needle in needles {
        assert!(
            SPEC_SYSTEM_PROMPT.contains(needle),
            "SPEC_SYSTEM_PROMPT must contain `{needle}`"
        );
    }
}

/// Assert the template block carries every required heading exactly once and
/// in the order the specification harness requires.
fn assert_spec_template_headings_in_order() {
    let start = SPEC_SYSTEM_PROMPT
        .find("The document must match this template exactly")
        .expect("SPEC_SYSTEM_PROMPT must introduce the template");
    let template = &SPEC_SYSTEM_PROMPT[start..];
    let end = template
        .find("Rules for the document:")
        .expect("SPEC_SYSTEM_PROMPT must end the template before its rules");
    let template = &template[..end];
    let mut previous_end = 0usize;
    for heading in SPEC_TEMPLATE_HEADINGS {
        let occurrences = template.matches(heading).count();
        assert_eq!(
            occurrences, 1,
            "SPEC_SYSTEM_PROMPT template must render `{heading}` exactly once"
        );
        let position = template
            .find(heading)
            .unwrap_or_else(|| panic!("SPEC_SYSTEM_PROMPT must contain `{heading}`"));
        assert!(
            position >= previous_end,
            "SPEC_SYSTEM_PROMPT must order `{heading}` after the heading before it"
        );
        previous_end = position + heading.len();
    }
}

/// The dirty-tree reconnaissance sentence the specification prompt must append
/// at the end of workflow step 1, after its existing final sentence and before
/// step 2.
const SPEC_DIRTY_TREE_RECONNAISSANCE_SENTENCE: &str = "When uncommitted changes are present, also check the working-tree diff and the scoped diff of each affected path with tools.diff(path?) during this reconnaissance.";

/// Workflow step 1's pre-existing reconnaissance text exactly as pinned, up to
/// the appended dirty-tree sentence.
const SPEC_PINNED_WORKFLOW_STEP_ONE_PREFIX: &str = "\
1. **Inspect the codebase (read-only) with `execute_script`:** match existing module boundaries,
   types, schemas and test harnesses before deciding anything. The confirmed Plan and the live codebase are the only sources of task scope: take each requirement from the confirmed Plan and each current module boundary, type and test harness from the live code, and let the code answer every question about how the repository behaves today. Never import requirements, test names, design choices or verification commands from `.plan/` or `.plans/` task, proposal or tracker documents: those documents are not specification sources, and a requirement the confirmed Plan did not state stays out of the specification. Read a task or tracker file only when the confirmed Plan explicitly directs modifying that exact path; then read only that path, to match that file's current structure (its existing table row, checklist line or heading), and copy nothing else from it. Read `AGENTS.md` and `README.md` when present
   and follow the relevant repository links they contain before deciding the design. Use `tools.list(glob?)`,
   `tools.grep(pattern, glob?)` and `tools.read(path, startLine?, endLine?)` (1-based inclusive line
   numbers). Prefer one script that gathers multiple facts over many separate tool calls.
   Never write, build, test, prompt the user, or pause for an intermediate confirmation.";

/// Core entry-point behavior: during reconnaissance, when the working tree has
/// uncommitted changes, the specification prompt requires checking the
/// working-tree diff and the scoped diff of each affected path.
#[test]
fn when_spec_prompt_given_dirty_tree_then_requires_scoped_diff_during_reconnaissance() {
    assert_spec_prompt_contains(&[SPEC_DIRTY_TREE_RECONNAISSANCE_SENTENCE, "tools.diff(path?)"]);
    assert!(
        SPEC_SYSTEM_PROMPT.contains(
            "Never write, build, test, prompt the user, or pause for an intermediate confirmation. When uncommitted changes are present, also check the working-tree diff and the scoped diff of each affected path with tools.diff(path?) during this reconnaissance.\n2. **Choose deep modules and the testing seams by policy:**"
        ),
        "the dirty-tree reconnaissance sentence must close workflow step 1 directly after its existing final sentence and before step 2"
    );
}

/// Contract and invariant check: appending the dirty-tree reconnaissance
/// sentence leaves workflow step 1's pre-existing text byte-identical up to the
/// insertion point and the following workflow steps intact.
#[test]
fn when_spec_prompt_given_existing_workflow_then_preserves_pinned_text() {
    assert!(
        SPEC_SYSTEM_PROMPT.contains(SPEC_PINNED_WORKFLOW_STEP_ONE_PREFIX),
        "SPEC_SYSTEM_PROMPT must preserve workflow step 1's pre-existing text byte for byte up to the insertion point"
    );
    assert!(
        SPEC_SYSTEM_PROMPT.contains(
            "\n2. **Choose deep modules and the testing seams by policy:** prefer deep modules with small public interfaces over shallow wrappers, avoid shallow pass-through wrappers, and\n"
        ),
        "workflow step 2 must stay byte-identical immediately after the appended reconnaissance sentence"
    );
    assert_spec_prompt_contains(&[
        "3. **Define exact contracts and write implementation-ready stories and criteria:**",
        "4. **Hand over:** call `finish_spec` with the complete specification as a markdown document.",
    ]);
    let step_one = SPEC_SYSTEM_PROMPT
        .find("1. **Inspect the codebase (read-only)")
        .expect("SPEC_SYSTEM_PROMPT must keep workflow step 1");
    let step_two = SPEC_SYSTEM_PROMPT
        .find("2. **Choose deep modules and the testing seams by policy:**")
        .expect("SPEC_SYSTEM_PROMPT must keep workflow step 2");
    let step_three = SPEC_SYSTEM_PROMPT
        .find("3. **Define exact contracts and write implementation-ready stories and criteria:**")
        .expect("SPEC_SYSTEM_PROMPT must keep workflow step 3");
    let step_four = SPEC_SYSTEM_PROMPT
        .find("4. **Hand over:** call `finish_spec`")
        .expect("SPEC_SYSTEM_PROMPT must keep workflow step 4");
    assert!(
        step_one < step_two && step_two < step_three && step_three < step_four,
        "the appended sentence must not reorder the existing workflow steps"
    );
}

/// Core entry-point behavior: a specification starts from repository guidance
/// and its links, and prefers deep modules with small public interfaces over
/// shallow wrappers.
#[test]
fn when_specifying_given_repository_context_then_prompt_requires_guidance_and_deep_modules() {
    assert_spec_prompt_contains(&[
        "Read `AGENTS.md` and `README.md` when present",
        "follow the relevant repository links they contain before deciding the design",
        "prefer deep modules with small public interfaces over shallow wrappers",
        "keep internal implementation details private",
        "avoid shallow pass-through wrappers",
        "Never write, build, test, prompt the user, or pause for an intermediate confirmation",
    ]);
}

/// Edge-case table across local collaborators: external I/O gets a testable
/// boundary, in-process and locally substitutable collaborators are exercised
/// directly, and doubles stay at non-deterministic external boundaries.
#[test]
fn when_testing_given_local_collaborators_then_prompt_requires_direct_exercise_and_external_only_doubles()
 {
    assert_spec_prompt_contains(&[
        "Require testable boundaries around external I/O",
        "inject external boundary dependencies",
        "Exercise in-process and locally substitutable collaborators directly with real collaborators or local stand-ins",
        "Use test doubles only at non-deterministic external boundaries",
        "network or RPC, the system clock, randomness, and the OS",
    ]);
}

/// Contract and invariant check: cross-module dependencies carry exact
/// signatures, internal collaborators and local persistence are never mocked,
/// testing covers executable source code only, and a documentation-only
/// specification carries exactly `None.` in all three testing subsections.
#[test]
fn when_defining_given_cross_module_dependencies_then_prompt_requires_exact_signatures() {
    assert_spec_prompt_contains(&[
        "Wherever producer and consumer modules depend on one another, including a single dependency",
        "state the exact function and type signatures",
        "including every parameter type and every return type",
        "never mock internal classes, services, or local persistence layers",
        "Scope testing decisions to executable source-code behavior only",
        "Testing decisions cover only executable source-code behavior",
        "A documentation-only specification that changes only documentation or human-facing content writes exactly `None.` under each of `### Test Seams`, `### Coverage Strategy`, and `### Prior Art`",
    ]);
}

/// Core entry-point behavior: a specification structures its stories as
/// independently verifiable vertical slices, and each acceptance criterion
/// stays inside one cohesive slice or module boundary instead of combining
/// requirements that are gated separately.
#[test]
fn when_specifying_given_independently_verifiable_stories_then_criteria_follow_vertical_slices() {
    assert_spec_prompt_contains(&[
        "Structure the user stories as independently verifiable vertical slices",
        "each story delivers one end-to-end slice of user-facing behaviour",
        "implemented and verified on its own",
        "never make a story's verification depend on a later story",
        "Keep each acceptance criterion scoped to one cohesive slice or module boundary",
        "rather than combining separately gated requirements into one criterion",
    ]);
}

/// Contract and invariant check: when documentation or tracker updates
/// accompany source changes, the specification names their exact target file
/// paths in `### Module Architecture`, and documentation, `README.md`, `TODO.md`
/// and `.plan/` or `.plans/` tracker files are examples rather than substitute
/// paths.
#[test]
fn when_specifying_given_accompanying_documentation_updates_then_module_architecture_names_exact_paths()
 {
    assert_spec_prompt_contains(&[
        "When documentation or tracker changes accompany the source changes",
        "name the exact target file paths in `### Module Architecture`",
        "documentation, `README.md`, `TODO.md`, and `.plan/` or `.plans/` tracker files",
        "are examples of the kinds of files to name, never substitutes for the exact path",
    ]);
}

/// Core entry-point behavior: the confirmed Plan and the live code are the
/// specification's only sources of task scope, tracker documents contribute no
/// requirements, test names, design choices or commands, a task or tracker file
/// is read only to match the exact path the Plan requires modifying, and testing
/// guidance stays architectural instead of prescribing shell commands.
#[test]
fn when_specifying_given_tracker_is_present_then_scope_and_testing_remain_authoritative() {
    assert_spec_prompt_contains(&[
        "The confirmed Plan and the live codebase are the only sources of task scope",
        "take each requirement from the confirmed Plan and each current module boundary, type and test harness from the live code",
        "Never import requirements, test names, design choices or verification commands from `.plan/` or `.plans/` task, proposal or tracker documents",
        "a requirement the confirmed Plan did not state stays out of the specification",
        "Read a task or tracker file only when the confirmed Plan explicitly directs modifying that exact path",
        "read only that path, to match that file's current structure (its existing table row, checklist line or heading)",
        "copy nothing else from it",
        "Keep every testing decision architectural",
        "describe test boundaries, keeper categories, seams and the cases each seam covers",
        "never prescribe `cargo test ...`, `cargo clippy ...`, `npm test`, a per-ticket verification gate, or a repository-wide verification command",
        "the tickets agent owns each ticket's narrow gate and the harness owns the full-suite and lint runs",
    ]);
}

/// Regression: the existing system opening marker, kickoff marker, workflow
/// handoff, template rules, and every required heading -- including section 7
/// and its subsections -- remain intact and ordered.
#[test]
fn when_preserving_given_specification_prompt_contract_then_kickoff_and_template_remain() {
    assert!(
        SPEC_SYSTEM_PROMPT.starts_with(SPEC_OPENING_MARKER),
        "SPEC_SYSTEM_PROMPT must keep its opening marker"
    );
    assert!(
        SPEC_KICKOFF_PROMPT.starts_with(SPEC_KICKOFF_MARKER),
        "SPEC_KICKOFF_PROMPT must keep its kickoff marker"
    );
    assert_spec_prompt_contains(&[
        "call `finish_spec` with the complete specification as a markdown document",
        "The document must match this template exactly",
        "Rules for the document:",
        "Use only the `##` and `###` headings above, once each and in this order",
        "Sections 1 to 6 and the `###` subsections under sections 4 and 5 are required",
        "Section 7 and its two `###` subsections are optional",
    ]);
    assert_spec_template_headings_in_order();
}

/// Empty/zero boundary: a documentation-only specification writes exactly
/// `None.` under each testing subsection, and the exported constants are not
/// empty.
#[test]
fn when_reviewing_given_documentation_only_specification_then_prompt_requires_none_for_testing_sections()
 {
    assert!(
        !SPEC_SYSTEM_PROMPT.is_empty(),
        "the exported specification prompt must not be empty"
    );
    assert!(
        !SPEC_KICKOFF_PROMPT.is_empty(),
        "the exported specification kickoff must not be empty"
    );
    assert_spec_prompt_contains(&[
        "A documentation-only specification that changes only documentation or human-facing content writes exactly `None.` under each of `### Test Seams`, `### Coverage Strategy`, and `### Prior Art`",
    ]);
}

/// Minimum valid boundary: a single cross-module dependency already requires
/// complete signatures with every parameter type and return type.
#[test]
fn when_defining_given_one_cross_module_dependency_then_prompt_requires_complete_signatures() {
    assert_spec_prompt_contains(&[
        "including a single dependency",
        "including every parameter type and every return type",
    ]);
}

/// Maximum limit boundary: the specification prompt declares no numeric limit
/// or upper boundary on the work it describes; the seam guidance stays a
/// preference rather than a hard cap.
#[test]
fn when_reviewing_given_unbounded_specification_prompt_then_no_numeric_limit_is_asserted() {
    let prompt = SPEC_SYSTEM_PROMPT.to_ascii_lowercase();
    for forbidden in ["at most ", "no more than ", "maximum of ", "upper limit"] {
        assert!(
            !prompt.contains(forbidden),
            "SPEC_SYSTEM_PROMPT must not declare a numeric limit: `{forbidden}`"
        );
    }
    assert_spec_prompt_contains(&["the ideal number is one"]);
}

/// Malformed/invalid payload boundary: the specification prompt is compile-time
/// static text, so there is no payload to validate; the kickoff marker and
/// ordered template are still verified.
#[test]
fn when_preserving_given_static_specification_prompt_then_kickoff_marker_is_verified() {
    assert!(
        SPEC_KICKOFF_PROMPT.starts_with(SPEC_KICKOFF_MARKER),
        "the static specification kickoff must keep its opening marker"
    );
    for needle in [
        "Turn it into one complete",
        "technical specification and hand it over with `finish_spec`",
        "Inspect the codebase read-only as needed; do not implement anything.",
    ] {
        assert!(
            SPEC_KICKOFF_PROMPT.contains(needle),
            "SPEC_KICKOFF_PROMPT must contain `{needle}`"
        );
    }
    assert_spec_template_headings_in_order();
}

/// Unauthorized/forbidden boundary: the specification prompts are static text
/// that implement no authorization boundary, so this contract only proves that
/// no access-control instruction is asserted as behavior.
#[test]
fn when_reviewing_given_specification_prompt_without_access_control_then_no_authorization_behavior_is_asserted()
 {
    for prompt in [SPEC_SYSTEM_PROMPT, SPEC_KICKOFF_PROMPT] {
        let prompt = prompt.to_ascii_lowercase();
        for forbidden in [
            "authorization header",
            "access control",
            "permission check",
            "authenticate",
        ] {
            assert!(
                !prompt.contains(forbidden),
                "the specification prompts must not define an authorization boundary: `{forbidden}`"
            );
        }
    }
}

/// The exact tracker-folding instruction the ticket-authoring pass already
/// relies on; the authorization wording must qualify it without rewriting it.
const TICKETS_TRACKER_FOLDING_NEEDLE: &str = "Fold `README.md`, `TODO.md`, documentation, and `.plan/`/`.plans/` tracker updates into the executable-behavior ticket whose deliverable needs them; never create standalone documentation or tracker tickets for those accompanying updates.";

/// Return Workflow Step 2 of the exported ticket prompt, the step that slices
/// the specification and places accompanying work.
fn tickets_step_two() -> &'static str {
    let start = TICKETS_SYSTEM_PROMPT
        .find("2. **Slice the specification into vertical slices:**")
        .expect("TICKETS_SYSTEM_PROMPT must keep its specification-slicing step");
    let end = TICKETS_SYSTEM_PROMPT
        .find("3. **Sequence a wide mechanical change as expand, migrate, contract:**")
        .expect("TICKETS_SYSTEM_PROMPT must keep its sequencing step");
    &TICKETS_SYSTEM_PROMPT[start..end]
}

/// Core entry-point behavior at the unauthorized/forbidden boundary:
/// accompanying documentation and tracker work is folded only when the
/// specification itself calls for it, while omitted work is never invented.
#[test]
fn when_authorizing_accompanying_work_given_specification_omits_updates_then_ticket_prompt_prohibits_invention()
 {
    let step_two = tickets_step_two();
    for needle in [
        TICKETS_TRACKER_FOLDING_NEEDLE,
        "Only fold documentation, `README.md`, `TODO.md`, or `.plan/`/`.plans/` tracker updates into a ticket when the specification itself calls for updating them",
        "do not invent tracker or documentation tasks that the specification omits",
        "never create standalone documentation or tracker tickets",
    ] {
        assert!(
            step_two.contains(needle),
            "Step 2 of TICKETS_SYSTEM_PROMPT must contain `{needle}`"
        );
    }
}

/// The eleven ticket fields the handoff schema must keep, in their required
/// order. The schema is the contract the harness renders every ticket from.
const TICKETS_FIELDS_IN_ORDER: [&str; 11] = [
    "id",
    "blocked_by",
    "blocks",
    "title",
    "objective",
    "acceptance_criteria",
    "prerequisites_assumed",
    "out_of_scope",
    "scope_of_changes",
    "test_expectations",
    "verification_gate",
];

/// Core entry-point behavior: one specification story implemented by several
/// tickets hands each ticket only the verbatim criteria its own changes make
/// true, so the ticket set still covers the whole story while no ticket claims
/// out-of-scope behaviour or repeats a criterion.
#[test]
fn when_assigning_criteria_given_shared_story_spans_tickets_then_each_ticket_carries_only_its_verbatim_scope()
 {
    for needle in [
        "copied verbatim from the specification story it implements",
        "without paraphrasing, shortening, rewording, or a leading checkbox marker",
        "When a specification story spans multiple tickets, copy into each ticket only the verbatim criteria from that story",
        "that this ticket's own `scope_of_changes` and `verification_gate` make true",
        "the union across the ticket set covers every criterion of the story",
        "Never copy a criterion for behaviour listed in this ticket's `out_of_scope`",
        "never carry duplicate or altered criteria from an earlier attempt",
    ] {
        assert!(
            TICKETS_SYSTEM_PROMPT.contains(needle),
            "TICKETS_SYSTEM_PROMPT must contain `{needle}`"
        );
    }
}

/// Contract and invariant check: adding the shared-story criteria rule leaves
/// the eleven handoff fields in their existing order and keeps
/// `expand, migrate, contract` stated by its single sequencing step.
#[test]
fn when_preserving_prompt_contracts_given_shared_story_guidance_then_fields_and_sequence_remain_stable()
 {
    assert_ticket_fields_in_order();
    assert_eq!(
        TICKETS_SYSTEM_PROMPT
            .matches("expand, migrate, contract")
            .count(),
        1,
        "Step 3 must remain the sole source of expand-migrate-contract sequencing"
    );
}

/// Return the handoff schema's field names in the order the prompt lists them.
fn ticket_field_names() -> Vec<&'static str> {
    let schema_start = TICKETS_SYSTEM_PROMPT
        .find("with exactly these fields:")
        .expect("TICKETS_SYSTEM_PROMPT must keep its handoff schema");
    let schema_end = TICKETS_SYSTEM_PROMPT
        .find("The `verification_gate` must demonstrate")
        .expect("TICKETS_SYSTEM_PROMPT must keep the verification-gate guidance after it");
    TICKETS_SYSTEM_PROMPT[schema_start..schema_end]
        .lines()
        .filter_map(|line| line.strip_prefix("- `"))
        .filter_map(|rest| rest.split_once("`: ").map(|(name, _)| name))
        .collect()
}

/// Assert the handoff schema still renders exactly its eleven fields, in order.
fn assert_ticket_fields_in_order() {
    assert_eq!(
        ticket_field_names(),
        TICKETS_FIELDS_IN_ORDER,
        "the handoff schema must keep exactly its eleven existing fields in order"
    );
}

/// The direct-producer rule the consumed-contract guidance must state: a
/// transitive ancestor is never a substitute for a direct `blocked_by` edge to
/// the ticket that produces the consumed type, field, function, or behavior.
const TICKETS_DIRECT_PRODUCER_RULE: &str = "Every in-set ticket that produces a type, field, function, or behavior the ticket consumes must appear directly in that ticket's `blocked_by` list: a transitive ancestor is never a substitute for a direct edge to the producer.";

/// Core entry-point behavior: a ticket that consumes a type, field, function,
/// or behavior another in-set ticket produces names that producing ticket
/// directly in its own `blocked_by` list instead of relying on a transitive
/// ancestor.
#[test]
fn when_preserving_ticket_guidance_given_consumed_sibling_contract_then_requires_direct_blocker() {
    assert_tickets_prompt_contains(&[TICKETS_DIRECT_PRODUCER_RULE]);
    let rule_sentence = TICKETS_SYSTEM_PROMPT
        .split_inclusive('.')
        .find(|sentence| {
            sentence.contains("must appear directly in that ticket's `blocked_by` list")
        })
        .expect("TICKETS_SYSTEM_PROMPT must state the direct-producer rule");
    for consumed in [
        "Every in-set ticket",
        "produces a type",
        "field",
        "function",
        "behavior",
        "the ticket consumes",
    ] {
        assert!(
            rule_sentence.contains(consumed),
            "the direct-producer rule must cover `{consumed}`: {rule_sentence}"
        );
    }
}

/// Contract and invariant check: adding the direct-producer rule leaves the
/// eleven handoff fields in their existing order and keeps every pinned ticket
/// instruction, including the consumed and produced contract wording.
#[test]
fn when_preserving_ticket_guidance_given_direct_producer_rule_then_keeps_schema_and_pinned_guidance()
 {
    assert_ticket_fields_in_order();
    assert_tickets_prompt_contains(&[
        "Turn the specification below into an ordered set of tickets without prompting the user.",
        "1. **Inspect the codebase (read-only) with `execute_script`:**",
        "2. **Slice the specification into vertical slices:**",
        "3. **Sequence a wide mechanical change as expand, migrate, contract:**",
        "4. **Look for prefactoring first:** make the change easy, then make the easy change.",
        "5. **Hand over:** call `finish_tickets` with the whole set.",
        "Batch small same-shape edits into one ticket only when they share one verification gate",
        TICKETS_TRACKER_FOLDING_NEEDLE,
        "When a ticket consumes a contract from a ticket named in its `blocked_by`, `prerequisites_assumed` must state the exact Rust module paths, type names, and complete function signatures, including every parameter type and every return type.",
        "When a ticket produces a contract for a ticket named in its `blocks`, `scope_of_changes` must state the exact public type names and complete function signatures, including every parameter type and every return type.",
        "Always distinguish the consumed prerequisite contract from the produced scope contract.",
        "Do not repeat expand-migrate-contract sequencing here: Step 3 remains its sole source.",
        "Do not invent an interface when the ticket has no applicable `blocked_by` dependency or no downstream `blocks` consumer; write `None.` instead.",
        "Use a narrow test selection (`cargo test <module>::tests`)",
    ]);
    assert_eq!(
        TICKETS_SYSTEM_PROMPT
            .matches("expand, migrate, contract")
            .count(),
        1,
        "Step 3 must remain the sole source of expand-migrate-contract sequencing"
    );
}

/// Assert every known literal is present in the exported ticket prompt.
fn assert_tickets_prompt_contains(needles: &[&str]) {
    for needle in needles {
        assert!(
            TICKETS_SYSTEM_PROMPT.contains(needle),
            "TICKETS_SYSTEM_PROMPT must contain `{needle}`"
        );
    }
}

/// Core entry-point behavior: the specification and the live code are the
/// ticket prompt's only sources of task scope, tracker documents supply no
/// scope beyond the exact path the specification requires editing, substantive
/// expectations name the BDD tests the ticket adds or updates, and the gate
/// stays on the touched module or target instead of a name-prefix filter or a
/// repository-wide run.
#[test]
fn when_authoring_tickets_given_specification_scope_then_gates_stay_slice_scoped() {
    assert_tickets_prompt_contains(&[
        "The specification below and the live codebase are the only sources of task scope",
        "take each requirement from the specification",
        "each current module boundary, type, schema and test harness from the live code",
        "Never recover requirements, test names, design choices or verification commands from the Plan",
        "`.plan/` or `.plans/` task, proposal or tracker documents",
        "a requirement the specification did not state stays out of the ticket set",
        "Inspect a task or tracker file only when the specification explicitly requires modifying that exact path",
        "read only that exact path",
        "copy nothing else from it",
    ]);

    let scope_line = TICKETS_SYSTEM_PROMPT
        .lines()
        .find(|line| line.contains("only sources of task scope"))
        .expect("the ticket prompt must name the sources of task scope");
    assert!(scope_line.contains("The specification below and the live codebase"));
    assert!(
        !scope_line.contains("Plan"),
        "the scope sources must not include the Plan: {scope_line}"
    );
    assert!(
        !scope_line.contains(".plan/"),
        "the scope sources must not include tracker documents: {scope_line}"
    );

    assert_tickets_prompt_contains(&[
        "Every substantive entry must name a BDD test this ticket adds or updates, never an unrelated test that already exists unchanged",
    ]);

    assert_tickets_prompt_contains(&[
        "Recommend a gate that covers the touched modules or one focused target and runs every BDD test this ticket names in `test_expectations`",
        "Use a narrow test selection (`cargo test <module>::tests`) for a touched module, or a target selection such as `cargo test --test <target>` for the touched test binary",
        "Prefer that module or target selection over a `when_*` name-prefix filter",
        "never prescribe repository-wide tests or lint (`cargo test`, `cargo clippy`) as a ticket gate",
        "the harness owns the full-suite and lint runs",
    ]);
}

/// The four exact Step 2 strings every existing triage-prompt consumer already
/// relies on; narrowing the Agent Brief criteria must not rewrite them.
const TRIAGE_LEGACY_STEP_TWO_NEEDLES: &[&str] = &[
    "A disagreement among scope, tests, gate and specification is a finding",
    "inconsistency in the ticket",
    "The notes of a classification are evidence",
    "restatement of the title or the objective is not evidence",
];

/// Return Workflow Step 2 of the exported triage prompt, the step that audits
/// every draft ticket against the draft set, the specification and the code.
fn triage_step_two() -> &'static str {
    let start = TRIAGE_SYSTEM_PROMPT
        .find("2. **Audit every draft ticket against what you found:**")
        .expect("TRIAGE_SYSTEM_PROMPT must keep its ticket-audit step");
    let end = TRIAGE_SYSTEM_PROMPT
        .find("3. **Classify each draft ticket**")
        .expect("TRIAGE_SYSTEM_PROMPT must keep its classification step");
    &TRIAGE_SYSTEM_PROMPT[start..end]
}

/// Assert Step 2 of the exported triage prompt carries every known literal.
fn assert_triage_step_two_contains(needles: &[&str]) {
    let step_two = triage_step_two();
    for needle in needles {
        assert!(
            step_two.contains(needle),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must contain `{needle}`"
        );
    }
}

/// Core entry-point behavior: triage audits every BDD test a ticket names in its
/// own expectations against that ticket's own gate, reports an unrun test as an
/// inconsistency, and treats a narrow module or target gate as complete rather
/// than flagging it for leaving broader transition-gate and review coverage out
/// -- while the existing Step 2 wording, shared-story narrowing, evidence and
/// blocked-triage retry contracts all survive.
#[test]
fn when_triaging_given_ticket_gate_is_narrow_then_audit_stays_ticket_local() {
    assert_triage_step_two_contains(&[
        "runs every BDD test named in that same ticket's own `test_expectations`",
        "a named test the gate never runs is an omission",
        "report every omission as an inconsistency in that ticket",
        "A gate that selects the touched module or one focused test target is narrow rather than incomplete",
        "do not flag it merely because the specification describes broader tests or lint that the transition gate and the review phase own",
    ]);

    let step_two = triage_step_two();
    for legacy in TRIAGE_LEGACY_STEP_TWO_NEEDLES {
        assert!(
            step_two.contains(legacy),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must keep the legacy wording `{legacy}`"
        );
    }
    for shared_story in [
        "a specification story is shared across multiple draft tickets",
        "a ticket carries a sibling ticket's verbatim criterion from that shared story",
        "narrow that ticket's `acceptance_criteria` in its Agent Brief to the criteria its own scope implements",
        "keep the classification `ready-for-agent`",
        "when the story is not shared",
        "no criteria are narrowed",
    ] {
        assert!(
            step_two.contains(shared_story),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must keep its shared-story condition `{shared_story}`"
        );
    }

    for blocked_triage_retry in [
        "A payload the boundary rejects comes back to you as a tool error naming the ticket and the field to fix",
        "A rejected payload never ends the pass",
        "Rejected payloads are corrections, not failures",
    ] {
        assert!(
            TRIAGE_SYSTEM_PROMPT.contains(blocked_triage_retry),
            "TRIAGE_SYSTEM_PROMPT must keep its blocked-triage retry wording `{blocked_triage_retry}`"
        );
    }
}

/// Core entry-point behavior: a ticket that only carries a sibling ticket's
/// verbatim criterion from a shared specification story stays ready for an
/// agent, with its Agent Brief criteria narrowed to its own self-contained
/// slice and the audited overlap recorded as evidence.
#[test]
fn when_triaging_given_shared_story_sibling_criterion_then_narrows_ready_agent_brief() {
    assert_triage_step_two_contains(&[
        "a specification story is shared across multiple draft tickets",
        "a ticket carries a sibling ticket's verbatim criterion from that shared story",
        "that ticket's own `scope_of_changes`, `test_expectations`, and `verification_gate` define a self-contained slice of the specification",
        "narrow that ticket's `acceptance_criteria` in its Agent Brief to the criteria its own scope implements",
        "record in the classification notes the audited overlap and that narrowing as evidence",
        "keep the classification `ready-for-agent`",
        "instead of marking it `needs-info` over that overlap",
    ]);
    for legacy in TRIAGE_LEGACY_STEP_TWO_NEEDLES {
        assert!(
            triage_step_two().contains(legacy),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must keep the legacy wording `{legacy}`"
        );
    }
}

/// Edge-case table across the narrowing boundary: the ticket-local slice
/// conditions are checked one by one, a qualifying multi-ticket story narrows
/// only its own criteria, and every unrelated inconsistency stays a finding.
#[test]
fn when_triaging_given_shared_story_boundary_cases_then_narrows_only_self_contained_slices() {
    let step_two = triage_step_two();
    let cases: &[(&str, &[&str])] = &[
        (
            "shared-story premise absent",
            &["when the story is not shared", "no criteria are narrowed"],
        ),
        (
            "sibling verbatim criterion absent",
            &["the criterion is the ticket's own rather than a sibling's"],
        ),
        (
            "ticket-local scope, tests or gate do not agree",
            &[
                "the ticket's own `scope_of_changes`, `test_expectations` and `verification_gate` do not define a self-contained slice",
                "no criteria are narrowed",
            ],
        ),
        (
            "qualifying story shared across several tickets and criteria",
            &[
                "shared across multiple draft tickets",
                "a sibling ticket's verbatim criterion from that shared story",
                "narrow that ticket's `acceptance_criteria` in its Agent Brief",
                "keep the classification `ready-for-agent`",
            ],
        ),
        (
            "unrelated inconsistency",
            &[
                "A disagreement among scope, tests, gate and specification is a finding",
                "Every other ticket, repository and specification inconsistency remains a finding",
                "classified by the existing rules below",
            ],
        ),
    ];
    for (case, needles) in cases {
        for needle in *needles {
            assert!(
                step_two.contains(needle),
                "Step 2 of TRIAGE_SYSTEM_PROMPT must keep `{needle}` for the {case} case"
            );
        }
    }
    assert_eq!(
        step_two
            .matches("narrow that ticket's `acceptance_criteria`")
            .count(),
        1,
        "only the qualifying shared-story overlap may direct a narrowing of Agent Brief criteria"
    );
    for unconditional in [
        "Always narrow",
        "always narrow",
        "narrow every ticket's `acceptance_criteria`",
    ] {
        assert!(
            !step_two.contains(unconditional),
            "the narrowing directive must stay conditional, never `{unconditional}`"
        );
    }
}

/// Core entry-point behavior: triage audits each assumed prerequisite against
/// the consumer's direct blockers and their recursively reachable blocker
/// ancestors, compares an ancestor producer's declared scope with the assumed
/// types, fields or signatures, and records the supplying producer chain in the
/// classification notes.
#[test]
fn when_auditing_triage_guidance_given_transitive_producer_then_requires_ancestry_evidence() {
    let step_two = triage_step_two();
    for needle in [
        "the direct blockers and their recursively reachable blocker ancestors",
        "follow every `blocked_by` chain to its end",
        "compare an ancestor producer's declared `scope_of_changes` with the assumed types, fields, or function signatures",
        "record in the notes the audited producer chain and what contract its scope supplies",
    ] {
        assert!(
            step_two.contains(needle),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must contain `{needle}`"
        );
    }
}

/// Contract and invariant check: an ancestor supplier audited as evidence makes
/// a redundant direct edge unnecessary without changing the draft dependency
/// list, an unsupplied prerequisite stays a finding, and the existing
/// shared-story narrowing wording survives exactly once.
#[test]
fn when_preserving_triage_guidance_given_ancestor_evidence_then_keeps_dependencies_and_shared_story_narrowing()
 {
    let step_two = triage_step_two();
    for needle in [
        "The absence of a redundant direct `blocked_by` edge to that ancestor supplier is not a finding by itself",
        "never mark the ticket `ready-for-human` or `needs-info` only because that direct edge is absent",
        "When neither the repository nor any direct or transitive `blocked_by` producer supplies an assumed prerequisite, that missing prerequisite is a finding under the existing classification rules",
        "the ready Agent Brief keeps the draft ticket's `blocked_by` list unchanged",
        "no dependency is added, removed, reordered, or duplicated",
    ] {
        assert!(
            step_two.contains(needle),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must contain `{needle}`"
        );
    }

    for brief_rule in [
        "the draft ticket's own dependency ids from its YAML front matter under ## Original Tickets, unchanged",
        "Never add a dependency, never drop one, never repeat one",
        "Carry the dependencies the draft ticket declared in its YAML front matter, unchanged, in the brief's blocked_by",
    ] {
        assert!(
            TRIAGE_SYSTEM_PROMPT.contains(brief_rule),
            "TRIAGE_SYSTEM_PROMPT must keep its dependency-preservation rule `{brief_rule}`"
        );
    }

    let narrowing = "narrow that ticket's `acceptance_criteria` in its Agent Brief to the criteria its own scope implements";
    assert_eq!(
        step_two.matches(narrowing).count(),
        1,
        "Step 2 must keep the shared-story narrowing wording `{narrowing}` exactly once"
    );
}

/// Regression: prompts this change does not direct -- diagnose, summary,
/// triage, and tickets -- gain no working-tree or scoped-diff mention and stay
/// non-empty.
#[test]
fn when_other_prompts_given_change_then_keep_no_new_diff_mention() {
    for (name, prompt) in [
        ("DIAGNOSE_SYSTEM_PROMPT", DIAGNOSE_SYSTEM_PROMPT),
        ("SUMMARY_SYSTEM_PROMPT", SUMMARY_SYSTEM_PROMPT),
        ("TRIAGE_SYSTEM_PROMPT", TRIAGE_SYSTEM_PROMPT),
        ("TICKETS_SYSTEM_PROMPT", TICKETS_SYSTEM_PROMPT),
    ] {
        assert!(
            !prompt.is_empty(),
            "{name} must stay a non-empty exported prompt"
        );
        assert!(
            !prompt.contains("tools.diff(path?)"),
            "{name} must gain no scoped-diff binding mention"
        );
        assert!(
            !prompt.contains("scoped diff"),
            "{name} must gain no scoped-diff instruction"
        );
        assert!(
            !prompt.contains(SPEC_DIRTY_TREE_RECONNAISSANCE_SENTENCE),
            "{name} must not receive the appended specification reconnaissance sentence"
        );
        assert!(
            !prompt.contains(PLAN_DIRTY_TREE_RECONNAISSANCE_BULLET),
            "{name} must not receive the appended plan reconnaissance bullet"
        );
    }
}

/// The removed-identifier sweep sentence the specification prompt must carry
/// verbatim in workflow step 3, after the sentence forbidding a plain restatement
/// of a plan decision and before workflow step 4.
const SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE: &str = "Whenever the confirmed Plan removes, renames, or relocates an existing function, type, route, command-line flag, DOM selector, or data-attribute/action identifier, run tools.grep separately for each removed or renamed literal or identifier across production code and test suites, rather than searching for a single representative name, and name every affected production file and every affected consumer test file in ### Module Architecture.";

/// Workflow step 3 of the exported specification prompt, from its own lead-in
/// sentence up to the start of workflow step 4.
fn spec_workflow_step_three() -> &'static str {
    let start = SPEC_SYSTEM_PROMPT
        .find("3. **Define exact contracts and write implementation-ready stories and criteria:**")
        .expect("SPEC_SYSTEM_PROMPT must keep workflow step 3");
    let end = SPEC_SYSTEM_PROMPT
        .find("4. **Hand over:**")
        .expect("SPEC_SYSTEM_PROMPT must keep workflow step 4");
    assert!(
        start < end,
        "workflow step 3 must stay before workflow step 4"
    );
    &SPEC_SYSTEM_PROMPT[start..end]
}

/// Core entry-point behavior: when the confirmed Plan removes an identifier, the
/// exported specification prompt requires one search per removed or renamed
/// literal and naming of every affected production and consumer test file.
#[test]
fn when_writing_specification_given_removed_identifier_then_prompt_requires_per_identifier_search_and_naming()
 {
    assert_eq!(
        SPEC_SYSTEM_PROMPT
            .matches(SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE)
            .count(),
        1,
        "SPEC_SYSTEM_PROMPT must contain the removed-identifier sweep sentence exactly once"
    );
    let step_three = spec_workflow_step_three();
    assert!(
        step_three.contains(SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE),
        "the removed-identifier sweep sentence must live inside workflow step 3"
    );
    assert!(
        SPEC_SYSTEM_PROMPT.contains(&format!(
            "implementation adds to it. {SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE}\n4. **Hand over:**"
        )),
        "the sweep sentence must follow the no-restatement sentence and precede workflow step 4"
    );
    for needle in [
        "run tools.grep separately for each removed or renamed literal or identifier",
        "across production code and test suites",
        "name every affected production file and every affected consumer test file in ### Module Architecture",
    ] {
        assert!(
            step_three.contains(needle),
            "workflow step 3 must contain `{needle}`"
        );
    }
}

/// Edge-case table over how many identifiers a confirmed Plan removes: a single
/// literal, several literals, and none at all.
const SPEC_REMOVED_IDENTIFIER_PLAN_CASES: &[(&str, &[&str])] = &[
    ("one removed identifier", &["login_handler"]),
    (
        "several removed identifiers",
        &[
            "login_handler",
            "SessionToken",
            "\"/api/v1/sessions\" route",
            "data-action=\"sign-out\"",
        ],
    ),
    ("no removed identifier", &[]),
];

/// Edge-case table over several removed identifiers: a plan that removes or
/// renames more than one literal must be told to search separately for each one
/// instead of searching once for a representative name.
#[test]
fn when_writing_specification_given_several_removed_identifiers_then_prompt_requires_separate_search_for_each()
 {
    let step_three = spec_workflow_step_three();
    let mut several_identifier_plans = 0usize;
    for (plan, removed_identifiers) in SPEC_REMOVED_IDENTIFIER_PLAN_CASES {
        if removed_identifiers.len() < 2 {
            continue;
        }
        several_identifier_plans += 1;
        assert!(
            step_three.contains(
                "run tools.grep separately for each removed or renamed literal or identifier"
            ),
            "a plan removing {count} identifiers ({plan}) must be told to search separately for each one",
            count = removed_identifiers.len()
        );
        assert!(
            step_three.contains("rather than searching for a single representative name"),
            "a plan removing {count} identifiers ({plan}) must be told not to search for one representative name",
            count = removed_identifiers.len()
        );
    }
    assert_eq!(
        several_identifier_plans, 1,
        "the edge-case table must exercise a plan that removes several identifiers"
    );
}

/// Empty/zero boundary: a plan that removes nothing owes no search beyond the
/// existing reconnaissance, because the sweep stays conditional on the confirmed
/// Plan removing, renaming, or relocating an identifier.
#[test]
fn when_writing_specification_given_no_removal_then_prompt_imposes_no_extra_search_beyond_reconnaissance()
 {
    let step_three = spec_workflow_step_three();
    assert!(
        SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE.starts_with(
            "Whenever the confirmed Plan removes, renames, or relocates an existing function"
        ),
        "the sweep must stay conditional on the confirmed Plan removing, renaming, or relocating an identifier"
    );
    let mut removal_free_plans = 0usize;
    for (plan, removed_identifiers) in SPEC_REMOVED_IDENTIFIER_PLAN_CASES {
        if !removed_identifiers.is_empty() {
            continue;
        }
        removal_free_plans += 1;
        let step_three_without_sweep =
            step_three.replace(SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE, "");
        assert!(
            !step_three_without_sweep.contains("tools.grep"),
            "outside the conditional sweep, workflow step 3 must impose no search duty on a plan that removes nothing ({plan})"
        );
    }
    assert_eq!(
        removal_free_plans, 1,
        "the edge-case table must exercise a plan that removes nothing"
    );
    assert_eq!(
        step_three.matches("run tools.grep").count(),
        1,
        "the conditional removed-identifier sweep must stay workflow step 3's only search obligation"
    );
    assert!(
        !SPEC_SYSTEM_PROMPT.is_empty() && !SPEC_KICKOFF_PROMPT.is_empty(),
        "the exported specification prompts must stay non-empty"
    );
}

/// Contract and invariant check: the template headings stay exactly once each in
/// the required order, and no numeric-limit or authorization-boundary phrase
/// reaches the specification prompt, which keeps the sweep sentence exactly once.
#[test]
fn when_writing_specification_given_existing_template_then_headings_and_forbidden_phrases_stay_unchanged()
 {
    assert_spec_template_headings_in_order();
    let prompt = SPEC_SYSTEM_PROMPT.to_ascii_lowercase();
    for forbidden in ["at most ", "no more than ", "maximum of ", "upper limit"] {
        assert!(
            !prompt.contains(forbidden),
            "SPEC_SYSTEM_PROMPT must declare no numeric limit: `{forbidden}`"
        );
    }
    for forbidden in [
        "authorization header",
        "access control",
        "permission check",
        "authenticate",
    ] {
        assert!(
            !prompt.contains(forbidden),
            "SPEC_SYSTEM_PROMPT must define no authorization boundary: `{forbidden}`"
        );
    }
    assert_eq!(
        SPEC_SYSTEM_PROMPT
            .matches(SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE)
            .count(),
        1,
        "the appended sweep sentence must stay the prompt's only copy"
    );
}

/// Contract and invariant check: workflow step 1 stays byte-identical to its
/// pinned prefix, the dirty-tree sentence stays immediately before workflow step
/// 2, and the steps keep the order 1, 2, 3, 4 with the sweep inside step 3.
#[test]
fn when_writing_specification_given_pinned_reconnaissance_step_then_step_order_and_prefix_stay_unchanged()
 {
    assert!(
        SPEC_SYSTEM_PROMPT.contains(SPEC_PINNED_WORKFLOW_STEP_ONE_PREFIX),
        "workflow step 1's pre-existing text must stay byte-identical up to the insertion point"
    );
    assert!(
        SPEC_SYSTEM_PROMPT.contains(&format!(
            "{SPEC_DIRTY_TREE_RECONNAISSANCE_SENTENCE}\n2. **Choose deep modules and the testing seams by policy:**"
        )),
        "the dirty-tree reconnaissance sentence must stay immediately before workflow step 2"
    );
    let step_one = SPEC_SYSTEM_PROMPT
        .find(SPEC_PINNED_WORKFLOW_STEP_ONE_PREFIX)
        .expect("workflow step 1 must keep its pinned prefix");
    let dirty_tree = SPEC_SYSTEM_PROMPT
        .find(SPEC_DIRTY_TREE_RECONNAISSANCE_SENTENCE)
        .expect("workflow step 1 must keep the dirty-tree sentence");
    let step_two = SPEC_SYSTEM_PROMPT
        .find("2. **Choose deep modules and the testing seams by policy:**")
        .expect("workflow step 2 must stay in place");
    let step_three = SPEC_SYSTEM_PROMPT
        .find("3. **Define exact contracts and write implementation-ready stories and criteria:**")
        .expect("workflow step 3 must stay in place");
    let sweep = SPEC_SYSTEM_PROMPT
        .find(SPEC_REMOVED_IDENTIFIER_SWEEP_SENTENCE)
        .expect("workflow step 3 must carry the sweep sentence");
    let step_four = SPEC_SYSTEM_PROMPT
        .find("4. **Hand over:**")
        .expect("workflow step 4 must stay in place");
    assert!(
        step_one < dirty_tree
            && dirty_tree < step_two
            && step_two < step_three
            && step_three < sweep
            && sweep < step_four,
        "the workflow must keep the order step 1, dirty-tree sentence, step 2, step 3, sweep, step 4"
    );
}

/// Regression: the pre-existing specification prompt contracts -- opening and
/// kickoff markers, workflow step text, handoff wording and the ordered template
/// rules -- keep holding after the sweep sentence is appended.
#[test]
fn when_writing_specification_given_existing_prompt_contracts_then_all_pre_existing_tests_still_pass()
 {
    assert!(
        SPEC_SYSTEM_PROMPT.starts_with(SPEC_OPENING_MARKER),
        "SPEC_SYSTEM_PROMPT must keep its opening marker"
    );
    assert!(
        SPEC_KICKOFF_PROMPT.starts_with(SPEC_KICKOFF_MARKER),
        "SPEC_KICKOFF_PROMPT must keep its kickoff marker"
    );
    assert_spec_prompt_contains(&[
        "3. **Define exact contracts and write implementation-ready stories and criteria:**",
        "Wherever producer and consumer modules depend on one another, including a single dependency",
        "Structure the user stories as independently verifiable vertical slices",
        "4. **Hand over:** call `finish_spec` with the complete specification as a markdown document.",
        "Rules for the document:",
    ]);
    assert_spec_template_headings_in_order();
}

/// The consumer-completion sentence the ticket prompt must append at the end of
/// its specification-slicing step: every file that still references a surface
/// the specification removes or renames is assigned to a ticket's scope.
const TICKETS_CONSUMER_ASSIGNMENT_SENTENCE: &str = "Verify with tools.grep that every production and test file referencing an identifier, selector, action, or test-suite label removed or renamed by the specification is assigned to the scope_of_changes of a ticket.";

/// Core entry-point behavior: when the specification removes or renames an
/// identifier, selector, action, or test-suite label, slicing requires every
/// production and test file that still references it to land in a ticket scope.
#[test]
fn when_slicing_tickets_given_removed_surface_references_then_prompt_requires_every_consumer_in_a_ticket_scope()
 {
    assert_tickets_prompt_contains(&[TICKETS_CONSUMER_ASSIGNMENT_SENTENCE]);
    assert_eq!(
        TICKETS_SYSTEM_PROMPT
            .matches(TICKETS_CONSUMER_ASSIGNMENT_SENTENCE)
            .count(),
        1,
        "the consumer-assignment sentence must appear exactly once in the whole ticket prompt"
    );
    let step_two = tickets_step_two();
    assert_eq!(
        step_two
            .matches(TICKETS_CONSUMER_ASSIGNMENT_SENTENCE)
            .count(),
        1,
        "the consumer-assignment sentence must appear exactly once in workflow step 2"
    );
    assert!(
        step_two
            .trim_end()
            .ends_with(TICKETS_CONSUMER_ASSIGNMENT_SENTENCE),
        "the consumer-assignment sentence must close workflow step 2 after the tracker-folding sentences and before step 3"
    );
}

/// The coupled-target rule the ticket prompt must append to its
/// verification-gate guidance: an edited file also exercised by another test
/// target pulls that target into the focused gate and, when it needs an edit,
/// into the ticket scope.
const TICKETS_COUPLED_TARGET_RULE: &str = "When a later ticket removes or renames symbols, selectors, or suite names inside a file that another test target also exercises or inspects, include that coupled test target in the later ticket's focused verification_gate target list, and include it in scope_of_changes as well when it needs an edit; name both coupled test targets in the gate rather than prescribing a repository-wide run.";

/// Return the exported ticket prompt's verification-gate guidance, the
/// paragraph that follows the handoff schema and precedes the dependency rules.
fn tickets_gate_guidance() -> &'static str {
    let start = TICKETS_SYSTEM_PROMPT
        .find("The `verification_gate` must demonstrate")
        .expect("TICKETS_SYSTEM_PROMPT must keep its verification-gate guidance");
    let end = TICKETS_SYSTEM_PROMPT
        .find("Every `blocked_by` and `blocks` entry must name an id")
        .expect("TICKETS_SYSTEM_PROMPT must keep the dependency rules after the gate guidance");
    &TICKETS_SYSTEM_PROMPT[start..end]
}

/// Core entry-point behavior: a later ticket editing a file that another test
/// target also exercises names that coupled target in its focused gate.
#[test]
fn when_gating_a_later_ticket_given_coupled_test_target_then_prompt_requires_it_in_focused_gate() {
    assert_tickets_prompt_contains(&[TICKETS_COUPLED_TARGET_RULE]);
    assert_eq!(
        TICKETS_SYSTEM_PROMPT
            .matches(TICKETS_COUPLED_TARGET_RULE)
            .count(),
        1,
        "the coupled-target rule must appear exactly once in the whole ticket prompt"
    );
    let guidance = tickets_gate_guidance();
    assert_eq!(
        guidance.matches(TICKETS_COUPLED_TARGET_RULE).count(),
        1,
        "the coupled-target rule must appear exactly once in the verification-gate guidance"
    );
}

/// Edge-case table, no-edit case: a coupled test target that needs no edit is
/// named in the focused gate only, and scope inclusion stays conditional on an
/// edit.
#[test]
fn when_gating_a_later_ticket_given_coupled_target_needs_no_edit_then_prompt_requires_gate_only_inclusion()
 {
    let guidance = tickets_gate_guidance();
    for needle in [
        "include that coupled test target in the later ticket's focused verification_gate target list",
        "name both coupled test targets in the gate rather than prescribing a repository-wide run",
    ] {
        assert!(
            guidance.contains(needle),
            "the verification-gate guidance must contain `{needle}`"
        );
    }
    let rule = guidance
        .split_inclusive(';')
        .find(|sentence| sentence.contains("include that coupled test target"))
        .expect("the verification-gate guidance must state the coupled-target rule");
    let gate_only = rule
        .split(", and include it in scope_of_changes")
        .next()
        .expect("the rule must separate gate inclusion from scope inclusion");
    assert!(
        gate_only.contains("focused verification_gate target list"),
        "the coupled target must join the focused gate without requiring an edit: {gate_only}"
    );
    assert!(
        !gate_only.contains("when it needs an edit"),
        "gate inclusion must be unconditional, while only scope inclusion waits for an edit: {gate_only}"
    );
    assert!(
        rule.contains("include it in scope_of_changes as well when it needs an edit"),
        "scope inclusion must stay conditional on the coupled target needing an edit: {rule}"
    );
}

/// Edge-case table, edit case: a coupled test target that needs an edit lands in
/// both the focused gate and the ticket's scope of changes.
#[test]
fn when_gating_a_later_ticket_given_coupled_target_needs_edit_then_prompt_requires_gate_and_scope_inclusion()
 {
    let guidance = tickets_gate_guidance();
    for needle in [
        "include that coupled test target in the later ticket's focused verification_gate target list",
        "include it in scope_of_changes as well when it needs an edit",
        "name both coupled test targets in the gate rather than prescribing a repository-wide run",
    ] {
        assert!(
            guidance.contains(needle),
            "the verification-gate guidance must contain `{needle}`"
        );
    }
    let rule = guidance
        .split_inclusive(';')
        .find(|sentence| sentence.contains("include that coupled test target"))
        .expect("the verification-gate guidance must state the coupled-target rule");
    let scope_clause = rule
        .split(", and include it in scope_of_changes")
        .nth(1)
        .expect("the rule must state when the coupled target belongs in scope_of_changes");
    assert!(
        scope_clause.contains("as well when it needs an edit"),
        "scope inclusion must name the edit case explicitly: {scope_clause}"
    );
}

/// Contract and invariant check: appending the consumer-assignment sentence and
/// the coupled-target rule leaves the handoff schema's eleven fields, the single
/// expand-migrate-contract sequencing statement, the only-sources-of-task-scope
/// line, and the five-step workflow unchanged.
#[test]
fn when_slicing_tickets_given_existing_handoff_then_fields_sequence_and_scope_sources_stay_unchanged()
 {
    assert_ticket_fields_in_order();
    assert_eq!(
        TICKETS_SYSTEM_PROMPT
            .matches("expand, migrate, contract")
            .count(),
        1,
        "Step 3 must remain the sole source of expand-migrate-contract sequencing"
    );

    let scope_line = TICKETS_SYSTEM_PROMPT
        .lines()
        .find(|line| line.contains("only sources of task scope"))
        .expect("the ticket prompt must name the sources of task scope");
    assert!(
        scope_line.contains("The specification below and the live codebase"),
        "the only scope sources must stay the specification and the live codebase: {scope_line}"
    );
    assert!(
        !scope_line.contains("Plan"),
        "the scope sources must not include the Plan: {scope_line}"
    );
    assert!(
        !scope_line.contains(".plan/"),
        "the scope sources must not include tracker documents: {scope_line}"
    );

    let workflow_start = TICKETS_SYSTEM_PROMPT
        .find("## Workflow")
        .expect("TICKETS_SYSTEM_PROMPT must keep its workflow heading");
    let workflow_end = TICKETS_SYSTEM_PROMPT
        .find("Scope every ticket behaviourally:")
        .expect("TICKETS_SYSTEM_PROMPT must end the workflow before the behavioural scoping note");
    let workflow = &TICKETS_SYSTEM_PROMPT[workflow_start..workflow_end];
    let steps: Vec<&str> = workflow
        .lines()
        .filter(|line| {
            line.chars().next().is_some_and(|c| c.is_ascii_digit()) && line.contains(". **")
        })
        .collect();
    assert_eq!(
        steps.len(),
        5,
        "the ticket prompt must keep exactly its five existing workflow steps: {steps:?}"
    );
    for (header, step) in [
        "1. **Inspect the codebase (read-only) with `execute_script`:** ",
        "2. **Slice the specification into vertical slices:**",
        "3. **Sequence a wide mechanical change as expand, migrate, contract:**",
        "4. **Look for prefactoring first:**",
        "5. **Hand over:** call `finish_tickets` with the whole set.",
    ]
    .iter()
    .zip(steps.iter())
    {
        assert!(
            step.starts_with(header),
            "workflow step must stay `{header}`, found `{step}`"
        );
    }
    assert!(
        !TICKETS_SYSTEM_PROMPT.contains("6. **"),
        "the ticket prompt must not gain a sixth workflow step"
    );
}

/// Regression: the pre-existing ticket prompt contracts -- opening, workflow
/// steps, tracker folding, handoff wording, and the narrow gate policy -- keep
/// holding after the two appends.
#[test]
fn when_slicing_tickets_given_existing_prompt_contracts_then_all_pre_existing_tests_still_pass() {
    assert_tickets_prompt_contains(&[
        "Turn the specification below into an ordered set of tickets without prompting the user.",
        "## Workflow",
        TICKETS_TRACKER_FOLDING_NEEDLE,
        "Batch small same-shape edits into one ticket only when they share one verification gate",
        "5. **Hand over:** call `finish_tickets` with the whole set.",
        "Use a narrow test selection (`cargo test <module>::tests`) for a touched module, or a target selection such as `cargo test --test <target>` for the touched test binary",
        "never prescribe repository-wide tests or lint (`cargo test`, `cargo clippy`) as a ticket gate",
        "the harness owns the full-suite and lint runs",
    ]);
    assert_ticket_fields_in_order();
    assert_eq!(
        TICKETS_SYSTEM_PROMPT
            .matches("expand, migrate, contract")
            .count(),
        1,
        "Step 3 must remain the sole source of expand-migrate-contract sequencing"
    );
}

/// The orphaned-consumer and cross-ticket ordering audit sentence the triage
/// prompt must append at the end of its ticket-audit step, after the existing
/// evidence sentence and before the classification step.
const TRIAGE_CONSUMER_AUDIT_SENTENCE: &str = "For every symbol, selector, attribute, route, or suite title removed or renamed by the specification or a draft ticket, search the whole repository including test suites with tools.grep; a test file that references a removed or renamed contract while no draft ticket includes that file in its scope_of_changes is a concrete broken-consumer omission, classified needs-info by default and naming the exact orphaned file and line in blocker_explanation and notes, reserving ready-for-human for a missing product decision; when an earlier ticket gates one test target while a later ticket removes or renames content in a file that the earlier target directly references without re-verifying or updating the earlier target in the later ticket, report that cross-ticket ordering omission with file-and-line evidence, distinguishing it from a legitimate narrow gate.";

/// Core entry-point behavior: the exported triage prompt requires a whole
/// repository consumer search for every removed or renamed surface, and the
/// audit sentence appears verbatim once inside the ticket-audit step.
#[test]
fn when_auditing_tickets_given_removed_surface_then_prompt_requires_whole_repository_consumer_search()
 {
    assert_triage_step_two_contains(&[TRIAGE_CONSUMER_AUDIT_SENTENCE]);
    assert_eq!(
        TRIAGE_SYSTEM_PROMPT
            .matches(TRIAGE_CONSUMER_AUDIT_SENTENCE)
            .count(),
        1,
        "the consumer audit sentence must appear exactly once in the whole triage prompt"
    );
    assert_eq!(
        triage_step_two()
            .matches(TRIAGE_CONSUMER_AUDIT_SENTENCE)
            .count(),
        1,
        "the consumer audit sentence must appear exactly once in the ticket-audit step"
    );
    assert!(
        triage_step_two()
            .trim_end()
            .ends_with(TRIAGE_CONSUMER_AUDIT_SENTENCE),
        "the consumer audit sentence must close workflow step 2 after the existing evidence sentence"
    );
    assert!(
        TRIAGE_SYSTEM_PROMPT.contains(&format!(
            "restatement of the title or the objective is not evidence. {TRIAGE_CONSUMER_AUDIT_SENTENCE}\n\n3. **Classify each draft ticket**"
        )),
        "the consumer audit sentence must follow the existing evidence sentence and precede workflow step 3"
    );
    for needle in [
        "For every symbol, selector, attribute, route, or suite title removed or renamed",
        "search the whole repository including test suites with tools.grep",
        "a test file that references a removed or renamed contract while no draft ticket includes that file in its scope_of_changes is a concrete broken-consumer omission",
    ] {
        assert!(
            triage_step_two().contains(needle),
            "the ticket-audit step must contain `{needle}`"
        );
    }
}

/// Edge-case table over the orphaned consumer, the coupled re-verification and
/// the legitimate narrow gate: an orphaned test consumer maps to needs-info with
/// its exact file and line as evidence, a later edit invalidating an earlier
/// gate maps to a cross-ticket ordering omission, and a legitimate narrow gate
/// stays acceptable.
const TRIAGE_CONSUMER_AUDIT_CASES: &[(&str, &[&str])] = &[
    (
        "orphaned test consumer",
        &[
            "a test file that references a removed or renamed contract while no draft ticket includes that file in its scope_of_changes",
            "is a concrete broken-consumer omission",
            "classified needs-info by default",
            "naming the exact orphaned file and line in blocker_explanation and notes",
            "reserving ready-for-human for a missing product decision",
        ],
    ),
    (
        "coupled re-verification",
        &[
            "when an earlier ticket gates one test target while a later ticket removes or renames content in a file that the earlier target directly references",
            "without re-verifying or updating the earlier target in the later ticket",
            "report that cross-ticket ordering omission with file-and-line evidence",
        ],
    ),
    (
        "legitimate narrow gate",
        &[
            "distinguishing it from a legitimate narrow gate",
            "A gate that selects the touched module or one focused test target is narrow rather than incomplete",
            "do not flag it merely because the specification describes broader tests or lint that the transition gate and the review phase own",
        ],
    ),
];

/// Edge-case table: each audited consumer case is classified as the prompt
/// states, with needs-info as the orphaned-consumer default and ready-for-human
/// reserved for a missing product decision.
#[test]
fn when_auditing_tickets_given_orphaned_test_consumer_then_prompt_requires_needs_info_with_file_and_line_evidence()
 {
    let step_two = triage_step_two();
    for (case, needles) in TRIAGE_CONSUMER_AUDIT_CASES {
        for needle in *needles {
            assert!(
                step_two.contains(needle),
                "the ticket-audit step must contain `{needle}` for the {case} case"
            );
        }
    }
    assert!(
        !step_two.contains("ready-for-human by default"),
        "an orphaned test consumer must not default to ready-for-human"
    );
    assert!(
        !step_two.contains("classified ready-for-human"),
        "only a missing product decision may reserve ready-for-human"
    );
}

/// Edge-case table: a later edit that invalidates an earlier ticket's gated test
/// target is reported as a cross-ticket ordering omission with file-and-line
/// evidence, never as a legitimate narrow gate.
#[test]
fn when_auditing_tickets_given_later_edit_invalidates_earlier_gate_then_prompt_reports_cross_ticket_ordering_omission()
 {
    let step_two = triage_step_two();
    for needle in [
        "when an earlier ticket gates one test target while a later ticket removes or renames content in a file that the earlier target directly references without re-verifying or updating the earlier target in the later ticket",
        "report that cross-ticket ordering omission with file-and-line evidence",
        "distinguishing it from a legitimate narrow gate",
    ] {
        assert!(
            step_two.contains(needle),
            "the ticket-audit step must contain `{needle}`"
        );
    }
    let ordering_clause = step_two
        .split("when an earlier ticket gates one test target")
        .nth(1)
        .expect("the ticket-audit step must state the cross-ticket ordering case")
        .split(';')
        .next()
        .expect("the cross-ticket ordering case must have a body");
    assert!(
        ordering_clause
            .contains("without re-verifying or updating the earlier target in the later ticket"),
        "the cross-ticket finding must stay conditional on the later ticket skipping re-verification: {ordering_clause}"
    );
    assert!(
        step_two.contains(
            "A gate that selects the touched module or one focused test target is narrow rather than incomplete"
        ),
        "a legitimate narrow gate must stay acceptable after the audit sentence is appended"
    );
    assert!(
        !step_two.contains(
            "A gate that selects the touched module or one focused test target is a cross-ticket ordering omission"
        ),
        "a legitimate narrow gate must never be reported as a cross-ticket ordering omission"
    );
}

/// Contract and invariant check: appending the audit sentence leaves the legacy
/// ticket-audit needles, the shared-story narrowing wording, the narrow-gate
/// acceptance sentence, the five wire states, the kickoff prompt and the
/// dependency-preservation rules unchanged.
#[test]
fn when_auditing_tickets_given_existing_triage_contract_then_legacy_narrowing_and_wire_states_stay_unchanged()
 {
    let step_two = triage_step_two();
    for legacy in TRIAGE_LEGACY_STEP_TWO_NEEDLES {
        assert!(
            step_two.contains(legacy),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must keep the legacy wording `{legacy}`"
        );
    }
    let narrowing = "narrow that ticket's `acceptance_criteria` in its Agent Brief to the criteria its own scope implements";
    assert_eq!(
        step_two.matches(narrowing).count(),
        1,
        "Step 2 must keep the shared-story narrowing wording exactly once"
    );
    for unconditional in [
        "Always narrow",
        "always narrow",
        "narrow every ticket's `acceptance_criteria`",
    ] {
        assert!(
            !step_two.contains(unconditional),
            "the narrowing directive must stay conditional, never `{unconditional}`"
        );
    }
    assert!(
        step_two.contains(
            "A gate that selects the touched module or one focused test target is narrow rather than incomplete"
        ),
        "the narrow-gate acceptance sentence must stay in Step 2"
    );

    for state in [
        "ready-for-agent",
        "ready-for-human",
        "needs-info",
        "done",
        "wontfix",
    ] {
        assert!(
            TRIAGE_SYSTEM_PROMPT.contains(state),
            "TRIAGE_SYSTEM_PROMPT must keep the wire state {state}"
        );
    }
    for retired in [
        "needs-clarification",
        "not-actionable",
        "ready_for_agent",
        "ready_for_human",
        "needs_info",
    ] {
        assert!(
            !TRIAGE_SYSTEM_PROMPT.contains(retired),
            "TRIAGE_SYSTEM_PROMPT must not name the retired wire value {retired}"
        );
    }

    for brief_rule in [
        "the draft ticket's own dependency ids from its YAML front matter under ## Original Tickets, unchanged",
        "Never add a dependency, never drop one, never repeat one",
        "Carry the dependencies the draft ticket declared in its YAML front matter, unchanged, in the brief's blocked_by",
    ] {
        assert!(
            TRIAGE_SYSTEM_PROMPT.contains(brief_rule),
            "TRIAGE_SYSTEM_PROMPT must keep its dependency-preservation rule `{brief_rule}`"
        );
    }

    assert_triage_kickoff_prompt_contract();
}

/// The triage kickoff prompt keeps its opening sentence, its closing
/// sentence, and no audit sentence.
fn assert_triage_kickoff_prompt_contract() {
    assert!(
        TRIAGE_KICKOFF_PROMPT.starts_with(
            "The tickets agent has handed over the draft ticket set, and no ticket has run yet."
        ),
        "TRIAGE_KICKOFF_PROMPT must keep its opening sentence"
    );
    assert!(
        TRIAGE_KICKOFF_PROMPT.ends_with(
            "Never ask the user anything, and never end your turn without the handoff.\n\n"
        ),
        "TRIAGE_KICKOFF_PROMPT must keep its closing sentence"
    );
    assert!(
        !TRIAGE_KICKOFF_PROMPT.contains(TRIAGE_CONSUMER_AUDIT_SENTENCE),
        "the kickoff prompt must stay unchanged by the audit sentence"
    );
}

/// Regression: the pre-existing triage prompt contracts -- opening, workflow
/// steps, category and state sections, the Agent Brief and output rules -- keep
/// holding after the audit sentence is appended.
#[test]
fn when_auditing_tickets_given_existing_prompt_contracts_then_all_pre_existing_tests_still_pass() {
    for needle in [
        "Classify the draft ticket set below and hand the classification over with finish_triage, without asking the user anything.",
        "1. **Inspect the repository (read-only) with execute_script:**",
        "2. **Audit every draft ticket against what you found:**",
        "3. **Classify each draft ticket** as exactly one category and exactly one state",
        "4. **Hand the whole report over with finish_triage:**",
        "## Categories (the category field)",
        "## States (the state field)",
        "## The Agent Brief (ready-for-agent only)",
        "## Output rules",
        "No other value exists.",
    ] {
        assert!(
            TRIAGE_SYSTEM_PROMPT.contains(needle),
            "TRIAGE_SYSTEM_PROMPT must keep `{needle}`"
        );
    }
    assert!(
        !TRIAGE_SYSTEM_PROMPT.contains("\n5. **"),
        "the triage prompt must not gain a fifth workflow step"
    );
    for legacy in TRIAGE_LEGACY_STEP_TWO_NEEDLES {
        assert!(
            triage_step_two().contains(legacy),
            "Step 2 of TRIAGE_SYSTEM_PROMPT must keep the legacy wording `{legacy}`"
        );
    }
}

/// A draft ticket template for the clarification-kickoff contract tests.
fn clarification_ticket(id: &str, title: &str) -> Ticket {
    Ticket {
        id: id.to_string(),
        blocked_by: Vec::new(),
        blocks: Vec::new(),
        title: title.to_string(),
        objective: "Placeholder objective.".to_string(),
        acceptance_criteria: vec!["Placeholder criterion.".to_string()],
        prerequisites_assumed: "Placeholder prerequisites.".to_string(),
        out_of_scope: vec!["Placeholder out of scope.".to_string()],
        scope_of_changes: vec!["Placeholder scope.".to_string()],
        test_expectations: vec!["when_placeholder_given_context_then_outcome".to_string()],
        verification_gate: "cargo test --test placeholder".to_string(),
    }
}

/// A triage classification template matching one draft ticket for the
/// clarification-kickoff contract tests.
fn clarification_classification(ticket: &Ticket, state: TriageState) -> TriageTicket {
    let agent_brief = if state == TriageState::ReadyForAgent {
        Some(AgentBrief {
            target_behavior: "Placeholder brief target.".to_string(),
            acceptance_criteria: vec!["Placeholder brief criterion.".to_string()],
            out_of_scope: vec!["Placeholder brief out of scope.".to_string()],
            blocked_by: Vec::new(),
        })
    } else {
        None
    };
    let blocker_explanation = if state == TriageState::ReadyForAgent {
        None
    } else {
        Some(format!("Placeholder blocker for {}.", ticket.id))
    };
    TriageTicket {
        ticket_id: ticket.id.clone(),
        ticket_title: ticket.title.clone(),
        category: TriageCategory::Enhancement,
        state,
        notes: vec![format!("Placeholder note for {}.", ticket.id)],
        blocker_explanation,
        agent_brief,
    }
}

/// Core entry-point behavior and maximum-limit boundary at the clarification
/// kickoff seam: the first line is the public marker constant, the
/// instructions require read-only repository inspection, a 1–3 sentence
/// summary, 1–3 numbered questions with 2–4 options and a simplicity-favouring
/// recommendation, and waiting for the user without calling `finish_plan`.
/// Actionable needs-info blockers render in draft-ticket order with every
/// draft ticket field, trimmed list entries, the `None.` marker for empty
/// lists, and a blocker explanation longer than the 600-byte retry cap in
/// full.
#[test]
fn when_triage_stops_given_needs_info_blockers_then_kickoff_carries_full_draft_details_beyond_the_retry_cap()
 {
    let long_explanation = format!(
        "{}The full blocker explanation ends with trailing-marker-9f3a.",
        "Clarification blocker detail that must stay untruncated. ".repeat(12)
    );
    assert!(
        long_explanation.len() > 600,
        "the blocker must exceed the 600-byte retry cap"
    );

    let detailed = Ticket {
        title: "Clarify alpha workflow".to_string(),
        objective: "Confirm how the alpha workflow resolves ambiguous requests.".to_string(),
        acceptance_criteria: vec![
            "Alpha accepts the confirmed default.".to_string(),
            "  Beta reports the trimmed boundary.  ".to_string(),
            "   ".to_string(),
        ],
        prerequisites_assumed: "The alpha triage types already compile.".to_string(),
        scope_of_changes: vec!["src/alpha.rs".to_string(), "tests/alpha.rs".to_string()],
        test_expectations: vec!["when_alpha_given_beta_then_gamma".to_string()],
        verification_gate: "cargo test --test alpha".to_string(),
        ..clarification_ticket("01-needs", "Clarify alpha workflow")
    };
    let mut detailed_classification =
        clarification_classification(&detailed, TriageState::NeedsInfo);
    detailed_classification.notes = vec![
        "Checked the alpha callers.".to_string(),
        "  Confirmed no existing clarification path.  ".to_string(),
    ];
    detailed_classification.blocker_explanation = Some(long_explanation.clone());

    let minimal = Ticket {
        title: "Clarify minimal case".to_string(),
        objective: "Settle the minimal clarification case.".to_string(),
        acceptance_criteria: Vec::new(),
        prerequisites_assumed: "Nothing is assumed.".to_string(),
        scope_of_changes: vec!["   ".to_string()],
        test_expectations: Vec::new(),
        verification_gate: "cargo test --test minimal".to_string(),
        ..clarification_ticket("02-minimal", "Clarify minimal case")
    };
    let mut minimal_classification = clarification_classification(&minimal, TriageState::NeedsInfo);
    minimal_classification.notes = vec!["   ".to_string()];
    minimal_classification.blocker_explanation = Some("Minimal blocker explanation.".to_string());

    let report = TriageReport {
        tickets: vec![minimal_classification, detailed_classification],
    };
    let set = TicketSet {
        tickets: vec![detailed, minimal],
    };

    let kickoff = clarification_kickoff(&report, &set);

    assert_eq!(
        kickoff.lines().next(),
        Some(CLARIFICATION_KICKOFF_MARKER),
        "the kickoff's first line must be the public marker constant"
    );
    assert_eq!(CLARIFICATION_KICKOFF_MARKER, "[TRIAGE CLARIFICATION]");
    for needle in [
        "read-only repository inspection",
        "1–3 sentence summary",
        "1–3 numbered questions",
        "2–4 options per question",
        "### Q<n>",
        "**Recommendation:**",
        "favouring simplicity",
        "waiting for the user",
        "without calling `finish_plan`",
    ] {
        assert!(
            kickoff.contains(needle),
            "the instructions must name `{needle}`"
        );
    }

    for needle in [
        "### 01-needs: Clarify alpha workflow",
        "needs-info",
        "Checked the alpha callers.",
        "Confirmed no existing clarification path.",
        "Confirm how the alpha workflow resolves ambiguous requests.",
        "The alpha triage types already compile.",
        "Alpha accepts the confirmed default.",
        "Beta reports the trimmed boundary.",
        "src/alpha.rs",
        "tests/alpha.rs",
        "when_alpha_given_beta_then_gamma",
        "cargo test --test alpha",
    ] {
        assert!(
            kickoff.contains(needle),
            "the kickoff must carry `{needle}`"
        );
    }
    assert_kickoff_draft_detail_boundaries(&kickoff, &long_explanation);
}

/// Boundary assertions for the detailed and minimal kickoff fixture: trimmed
/// note and list entries, the untruncated over-cap blocker explanation,
/// draft-ticket rendering order, and the minimal ticket's empty-list markers.
fn assert_kickoff_draft_detail_boundaries(kickoff: &str, long_explanation: &str) {
    assert!(
        !kickoff.contains("  Confirmed no existing clarification path.  "),
        "note entries must be trimmed"
    );
    assert!(
        !kickoff.contains("  Beta reports the trimmed boundary.  "),
        "list entries must be trimmed"
    );
    assert!(
        kickoff.contains(long_explanation),
        "a blocker explanation longer than 600 bytes must be carried in full"
    );
    assert!(
        kickoff.contains("trailing-marker-9f3a"),
        "the tail of an over-600-byte blocker explanation must survive"
    );
    assert!(
        kickoff.len() > long_explanation.len(),
        "the kickoff must not truncate the blocker explanation to the retry cap"
    );

    let detailed_position = kickoff
        .find("### 01-needs: Clarify alpha workflow")
        .expect("the detailed blocker must render");
    let minimal_position = kickoff
        .find("### 02-minimal: Clarify minimal case")
        .expect("the minimal blocker must render");
    assert!(
        detailed_position < minimal_position,
        "actionable blockers must render in draft-ticket order, not report order"
    );

    let minimal_section = &kickoff[minimal_position..];
    assert!(
        minimal_section.contains("None."),
        "empty list fields must render the `None.` marker"
    );
    assert!(
        !minimal_section.contains("-  \n"),
        "blank list entries must be dropped instead of rendered as bullets"
    );
}

/// Core entry-point behavior for a mixed blocked report: needs-info and
/// ready-for-human blockers keep every full draft ticket field, while each
/// wontfix item appears only with identifier, title, state and blocker
/// explanation under an explicit read-only out-of-scope/non-question heading,
/// with none of its notes or draft ticket fields rendered.
#[test]
fn when_triage_stops_given_mixed_wontfix_report_then_kickoff_marks_wontfix_as_read_only_context() {
    let needs = Ticket {
        title: "Confirm needs-info field".to_string(),
        objective: "NEEDS-OBJECTIVE-VALUE".to_string(),
        acceptance_criteria: vec!["NEEDS-CRITERION-VALUE".to_string()],
        prerequisites_assumed: "NEEDS-PREREQUISITES-VALUE".to_string(),
        scope_of_changes: vec!["NEEDS-SCOPE-VALUE".to_string()],
        test_expectations: vec!["when_needs_given_context_then_outcome".to_string()],
        verification_gate: "cargo test --test needs".to_string(),
        ..clarification_ticket("01-needs", "Confirm needs-info field")
    };
    let mut needs_classification = clarification_classification(&needs, TriageState::NeedsInfo);
    needs_classification.notes = vec!["NEEDS-NOTE-VALUE".to_string()];
    needs_classification.blocker_explanation = Some("NEEDS-EXPLANATION-VALUE".to_string());

    let human = Ticket {
        title: "Confirm human field".to_string(),
        objective: "HUMAN-OBJECTIVE-VALUE".to_string(),
        acceptance_criteria: vec!["HUMAN-CRITERION-VALUE".to_string()],
        prerequisites_assumed: "HUMAN-PREREQUISITES-VALUE".to_string(),
        scope_of_changes: vec!["HUMAN-SCOPE-VALUE".to_string()],
        test_expectations: vec!["when_human_given_context_then_outcome".to_string()],
        verification_gate: "cargo test --test human".to_string(),
        ..clarification_ticket("02-human", "Confirm human field")
    };
    let mut human_classification = clarification_classification(&human, TriageState::ReadyForHuman);
    human_classification.notes = vec!["HUMAN-NOTE-VALUE".to_string()];
    human_classification.blocker_explanation = Some("HUMAN-EXPLANATION-VALUE".to_string());

    let wontfix = Ticket {
        title: "Retire obsolete gamma".to_string(),
        objective: "WONTFIX-OBJECTIVE-MUST-NOT-APPEAR".to_string(),
        acceptance_criteria: vec!["WONTFIX-CRITERION-MUST-NOT-APPEAR".to_string()],
        prerequisites_assumed: "WONTFIX-PREREQUISITES-MUST-NOT-APPEAR".to_string(),
        out_of_scope: vec!["WONTFIX-OUT-OF-SCOPE-MUST-NOT-APPEAR".to_string()],
        scope_of_changes: vec!["WONTFIX-SCOPE-MUST-NOT-APPEAR".to_string()],
        test_expectations: vec!["WONTFIX-TEST-MUST-NOT-APPEAR".to_string()],
        verification_gate: "cargo test --test WONTFIX-GATE-MUST-NOT-APPEAR".to_string(),
        ..clarification_ticket("03-wontfix", "Retire obsolete gamma")
    };
    let mut wontfix_classification = clarification_classification(&wontfix, TriageState::Wontfix);
    wontfix_classification.notes = vec!["WONTFIX-NOTE-MUST-NOT-APPEAR".to_string()];
    wontfix_classification.blocker_explanation =
        Some("Gamma duplicates existing behavior outside this run's scope.".to_string());

    let second_wontfix = Ticket {
        title: "Drop legacy delta".to_string(),
        objective: "WONTFIX2-OBJECTIVE-MUST-NOT-APPEAR".to_string(),
        ..clarification_ticket("04-wontfix", "Drop legacy delta")
    };
    let mut second_wontfix_classification =
        clarification_classification(&second_wontfix, TriageState::Wontfix);
    second_wontfix_classification.blocker_explanation =
        Some("Delta is redundant; this run will not execute it.".to_string());

    let report = TriageReport {
        tickets: vec![
            needs_classification,
            human_classification,
            wontfix_classification,
            second_wontfix_classification,
        ],
    };
    let set = TicketSet {
        tickets: vec![needs, human, wontfix, second_wontfix],
    };

    let kickoff = clarification_kickoff(&report, &set);
    assert_eq!(kickoff.lines().next(), Some(CLARIFICATION_KICKOFF_MARKER));

    for needle in [
        "### 01-needs: Confirm needs-info field",
        "needs-info",
        "NEEDS-NOTE-VALUE",
        "NEEDS-EXPLANATION-VALUE",
        "NEEDS-OBJECTIVE-VALUE",
        "NEEDS-PREREQUISITES-VALUE",
        "NEEDS-CRITERION-VALUE",
        "NEEDS-SCOPE-VALUE",
        "when_needs_given_context_then_outcome",
        "cargo test --test needs",
        "### 02-human: Confirm human field",
        "ready-for-human",
        "HUMAN-NOTE-VALUE",
        "HUMAN-EXPLANATION-VALUE",
        "HUMAN-OBJECTIVE-VALUE",
        "HUMAN-PREREQUISITES-VALUE",
        "HUMAN-CRITERION-VALUE",
        "HUMAN-SCOPE-VALUE",
        "when_human_given_context_then_outcome",
        "cargo test --test human",
    ] {
        assert!(
            kickoff.contains(needle),
            "the kickoff must carry `{needle}`"
        );
    }

    for needle in [
        "### 03-wontfix: Retire obsolete gamma",
        "wontfix",
        "Gamma duplicates existing behavior outside this run's scope.",
        "### 04-wontfix: Drop legacy delta",
        "Delta is redundant; this run will not execute it.",
    ] {
        assert!(
            kickoff.contains(needle),
            "the kickoff must carry wontfix context `{needle}`"
        );
    }

    let wontfix_heading = "## Out-of-scope / non-question context";
    let heading_position = kickoff.find(wontfix_heading).expect(
        "co-occurring wontfix items must have an explicit out-of-scope/non-question heading",
    );
    let actionable_position = kickoff
        .find("## Actionable blockers")
        .expect("actionable blockers must have their own section");
    assert!(
        actionable_position < heading_position,
        "the wontfix context section must follow the actionable blockers"
    );
    assert!(
        !kickoff[..heading_position].contains("### 03-wontfix"),
        "wontfix items belong only in the out-of-scope context section"
    );
    let wontfix_section = &kickoff[heading_position..];
    assert!(
        wontfix_section.contains("read-only"),
        "the wontfix section must be marked read-only"
    );
    assert!(
        wontfix_section.contains("not questions for the user"),
        "the wontfix section must be marked as non-question context"
    );

    for forbidden in [
        "WONTFIX-OBJECTIVE-MUST-NOT-APPEAR",
        "WONTFIX-CRITERION-MUST-NOT-APPEAR",
        "WONTFIX-PREREQUISITES-MUST-NOT-APPEAR",
        "WONTFIX-OUT-OF-SCOPE-MUST-NOT-APPEAR",
        "WONTFIX-SCOPE-MUST-NOT-APPEAR",
        "WONTFIX-TEST-MUST-NOT-APPEAR",
        "WONTFIX-GATE-MUST-NOT-APPEAR",
        "WONTFIX-NOTE-MUST-NOT-APPEAR",
        "WONTFIX2-OBJECTIVE-MUST-NOT-APPEAR",
    ] {
        assert!(
            !kickoff.contains(forbidden),
            "wontfix draft fields and notes must not render: `{forbidden}`"
        );
    }
}

/// Regression and contract check for authorizing classifications beside a
/// blocker: ready-for-agent and done tickets, their draft fields and every
/// Agent Brief value are omitted entirely, while the waiting instructions and
/// the separate pinned plan system prompt remain intact.
#[test]
fn when_triage_stops_given_ready_and_done_tickets_then_kickoff_omits_them_and_waiting_instructions_are_present()
 {
    let blocker = Ticket {
        title: "Settle blocker question".to_string(),
        objective: "BLOCKER-OBJECTIVE-VALUE".to_string(),
        acceptance_criteria: vec!["BLOCKER-CRITERION-VALUE".to_string()],
        prerequisites_assumed: "BLOCKER-PREREQUISITES-VALUE".to_string(),
        scope_of_changes: vec!["BLOCKER-SCOPE-VALUE".to_string()],
        test_expectations: vec!["when_blocker_given_context_then_outcome".to_string()],
        verification_gate: "cargo test --test blocker".to_string(),
        ..clarification_ticket("01-blocker", "Settle blocker question")
    };
    let mut blocker_classification = clarification_classification(&blocker, TriageState::NeedsInfo);
    blocker_classification.notes = vec!["BLOCKER-NOTE-VALUE".to_string()];
    blocker_classification.blocker_explanation = Some("BLOCKER-EXPLANATION-VALUE".to_string());

    let ready = Ticket {
        title: "Ready agent ticket".to_string(),
        objective: "READY-OBJECTIVE-MUST-NOT-APPEAR".to_string(),
        acceptance_criteria: vec!["READY-CRITERION-MUST-NOT-APPEAR".to_string()],
        prerequisites_assumed: "READY-PREREQUISITES-MUST-NOT-APPEAR".to_string(),
        out_of_scope: vec!["READY-OUT-OF-SCOPE-MUST-NOT-APPEAR".to_string()],
        scope_of_changes: vec!["READY-SCOPE-MUST-NOT-APPEAR".to_string()],
        test_expectations: vec!["when_ready_given_context_then_outcome".to_string()],
        verification_gate: "cargo test --test READY-GATE-MUST-NOT-APPEAR".to_string(),
        ..clarification_ticket("02-ready", "Ready agent ticket")
    };
    let mut ready_classification = clarification_classification(&ready, TriageState::ReadyForAgent);
    ready_classification.agent_brief = Some(AgentBrief {
        target_behavior: "READY-BRIEF-TARGET-MUST-NOT-APPEAR".to_string(),
        acceptance_criteria: vec!["READY-BRIEF-CRITERION-MUST-NOT-APPEAR".to_string()],
        out_of_scope: vec!["READY-BRIEF-OUT-OF-SCOPE-MUST-NOT-APPEAR".to_string()],
        blocked_by: Vec::new(),
    });

    let done = Ticket {
        title: "Done ticket".to_string(),
        objective: "DONE-OBJECTIVE-MUST-NOT-APPEAR".to_string(),
        acceptance_criteria: vec!["DONE-CRITERION-MUST-NOT-APPEAR".to_string()],
        prerequisites_assumed: "DONE-PREREQUISITES-MUST-NOT-APPEAR".to_string(),
        scope_of_changes: vec!["DONE-SCOPE-MUST-NOT-APPEAR".to_string()],
        test_expectations: vec!["when_done_given_context_then_outcome".to_string()],
        verification_gate: "cargo test --test DONE-GATE-MUST-NOT-APPEAR".to_string(),
        ..clarification_ticket("03-done", "Done ticket")
    };
    let mut done_classification = clarification_classification(&done, TriageState::Done);
    done_classification.blocker_explanation = Some("DONE-EXPLANATION-MUST-NOT-APPEAR".to_string());

    let report = TriageReport {
        tickets: vec![
            blocker_classification,
            ready_classification,
            done_classification,
        ],
    };
    let set = TicketSet {
        tickets: vec![blocker, ready, done],
    };

    let kickoff = clarification_kickoff(&report, &set);
    assert_eq!(kickoff.lines().next(), Some(CLARIFICATION_KICKOFF_MARKER));

    for needle in [
        "read-only repository inspection",
        "1–3 sentence summary",
        "1–3 numbered questions",
        "2–4 options per question",
        "### Q<n>",
        "**Recommendation:**",
        "favouring simplicity",
        "waiting for the user",
        "without calling `finish_plan`",
        "### 01-blocker: Settle blocker question",
        "needs-info",
        "BLOCKER-EXPLANATION-VALUE",
        "BLOCKER-OBJECTIVE-VALUE",
    ] {
        assert!(
            kickoff.contains(needle),
            "the kickoff must carry `{needle}`"
        );
    }

    for forbidden in [
        "02-ready",
        "Ready agent ticket",
        "ready-for-agent",
        "READY-OBJECTIVE-MUST-NOT-APPEAR",
        "READY-PREREQUISITES-MUST-NOT-APPEAR",
        "READY-CRITERION-MUST-NOT-APPEAR",
        "READY-OUT-OF-SCOPE-MUST-NOT-APPEAR",
        "READY-SCOPE-MUST-NOT-APPEAR",
        "READY-GATE-MUST-NOT-APPEAR",
        "when_ready_given_context_then_outcome",
        "READY-BRIEF-TARGET-MUST-NOT-APPEAR",
        "READY-BRIEF-CRITERION-MUST-NOT-APPEAR",
        "READY-BRIEF-OUT-OF-SCOPE-MUST-NOT-APPEAR",
        "03-done",
        "Done ticket",
        "**State:** done",
        "DONE-OBJECTIVE-MUST-NOT-APPEAR",
        "DONE-PREREQUISITES-MUST-NOT-APPEAR",
        "DONE-CRITERION-MUST-NOT-APPEAR",
        "DONE-SCOPE-MUST-NOT-APPEAR",
        "DONE-GATE-MUST-NOT-APPEAR",
        "when_done_given_context_then_outcome",
        "DONE-EXPLANATION-MUST-NOT-APPEAR",
    ] {
        assert!(
            !kickoff.contains(forbidden),
            "ready-for-agent and done content must be omitted: `{forbidden}`"
        );
    }
    assert!(
        !PLAN_SYSTEM_PROMPT.contains(CLARIFICATION_KICKOFF_MARKER),
        "the clarification kickoff must stay separate from the pinned plan system prompt"
    );
}
