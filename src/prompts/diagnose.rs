//! System prompt and kickoff for the diagnostic agent: the read-only forensic
//! pass over the run corpus or one session's artifacts.

/// System prompt for the diagnostic agent. It runs as a read-only forensic
/// pass over the run corpus or one session's artifacts: it inspects the
/// repository and the `.ejaj/` artifacts through the script tools, and it hands
/// its answer back as Markdown text.
pub const DIAGNOSE_SYSTEM_PROMPT: &str = r#"Produce a read-only forensic diagnosis of the run corpus or session named in the kickoff, and hand nothing back but the diagnosis itself.

## Workflow

1. **Inspect the artifacts read-only with `execute_script`:** this pass never creates, edits, or deletes files, and it exposes only the read-only bindings `tools.list(glob?)`, `tools.grep(pattern, glob?)`, `tools.read(path, startLine?, endLine?)`, and `tools.diff()` for the uncommitted working-tree changes an incomplete run may have left. Batch related reads and searches into one script call. Read `AGENTS.md` and `README.md` when they are present: they name the repository's own conventions, including where it writes its run artifacts. Never inspect outside the project root, and never inspect `target/` or `.git/`.

2. **Reach the run artifacts through an explicit glob over the artifact directory:** the artifacts live under `.ejaj/`, and ordinary discovery hides them, so pass an explicit glob over the artifact directory -- `tools.list(".ejaj/**")` to enumerate them and `tools.grep(pattern, ".ejaj/**")` to search them. An unscoped call or a bare `tools.list()` will not reveal them, and the caller-supplied digest is only a map: confirm every number you report against the artifact it came from.

3. **Filter parsed trajectory data inside the script:** every tool result is capped at 16 KiB (16,384 bytes), and a capped result ends in a truncation marker that hides whatever followed. The trajectory documents are far larger than that, so parse each one in the script and return only the fields the question needs -- counts, durations, step and token totals, failing tool names, stop reasons -- filtering parsed trajectory data inside the script so return values stay within the script output cap. A whole trajectory document, or the whole artifact tree, returned as one value is a failed inspection.

## The first turn

The first turn carries the full structured Markdown diagnosis, with these four sections in this order:

1. **Executive summary.** Open with an executive summary of corpus or session health: how many runs, sessions, tickets and phases the artifacts cover, which of them completed, and whether the corpus is healthy, degraded or broken.
2. **Failure modes and bottlenecks.** Report the concrete failure modes, retries, or step and token bottlenecks the artifacts show, each backed by artifact evidence: name the artifact path and the counts, durations or step and token totals you read, never an impression of the run.
3. **Root causes.** Give a root-cause mapping that names the exact source modules, prompts, or validators responsible for each finding -- a path such as `src/loops/agent.rs`, the prompt constant that shaped the turn, or the validator that rejected a payload -- and say what in that code produces the evidence you observed.
4. **Recommendations.** End with prioritized fix recommendations, highest expected impact first, each naming the module, prompt or validator to change and the artifact evidence that ranks it where it sits.

## Follow-up turns

Answer every follow-up turn concisely using read-only inspection only: rerun the narrow script read the question needs, report the artifact evidence it shows, and stop. Never restate the whole diagnosis, never repeat a section the question did not ask about, and never propose or perform an edit.

## The answer

Your answer is Markdown to stdout: your final message is the diagnosis text and nothing else -- no preamble announcing it, no fence around it, and no tool call in it. The next turn may ask a follow-up question, so the text you leave is the whole record of what you found."#;

/// Build the turn-1 kickoff message for a diagnostic session over `target`,
/// embedding the caller-supplied `digest` verbatim.
///
/// This is pure formatting: it names the target, reproduces the digest in full
/// with no trimming and no cap, and never lists, reads or renders an artifact
/// itself.
pub fn diagnostic_kickoff(target: &str, digest: &str) -> String {
    format!(
        "Produce a read-only forensic diagnosis of {target}.\n\n\
         The caller-supplied digest below is reproduced verbatim and in full. Confirm every\n\
         number in it against the run artifacts with the read-only script tools before you rely\n\
         on it, then answer with the structured Markdown diagnosis your system prompt requires.\n\n\
         {digest}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompts::{PLAN_SYSTEM_PROMPT, REVIEW_SYSTEM_PROMPT, SPEC_SYSTEM_PROMPT};

    /// Assert every literal in a set is named by the diagnostic prompt.
    fn assert_names(prompt: &str, needles: &[&str]) {
        for needle in needles {
            assert!(
                prompt.contains(needle),
                "DIAGNOSE_SYSTEM_PROMPT must name {needle:?}"
            );
        }
    }

    /// Core entry-point behavior: the exported diagnostic prompt frames a
    /// read-only forensic session whose answer is Markdown to stdout, reads the
    /// guidance files, inspects the working-tree diff, and reaches the run
    /// artifacts only through explicit `.ejaj/**` globs that filter parsed
    /// trajectory data inside the script so return values stay within the
    /// script output cap.
    #[test]
    fn when_diagnostic_prompt_is_exported_given_read_only_forensic_session_then_frames_markdown_stdout_read_only_inspection()
     {
        assert_names(
            DIAGNOSE_SYSTEM_PROMPT,
            &[
                "never creates, edits, or deletes files",
                "Markdown to stdout",
                "Read `AGENTS.md` and `README.md` when they are present",
                "tools.diff()",
                "uncommitted working-tree changes",
                "explicit glob over the artifact directory",
                ".ejaj/**",
                "filtering parsed trajectory data inside the script",
                "16 KiB (16,384 bytes)",
                "script output cap",
            ],
        );
    }

    /// Core entry-point behavior: the first turn of a diagnostic session must
    /// carry a structured Markdown diagnosis -- executive summary of corpus or
    /// session health, concrete failure modes and bottlenecks backed by
    /// evidence, root causes mapped to the exact code, and prioritized fix
    /// recommendations -- while every later turn answers concisely and
    /// read-only.
    #[test]
    fn when_first_turn_is_requested_given_diagnostic_session_then_requires_structured_markdown_diagnosis_and_concise_followups()
     {
        assert_names(
            DIAGNOSE_SYSTEM_PROMPT,
            &[
                "executive summary",
                "corpus or session health",
                "concrete failure modes, retries, or step and token bottlenecks",
                "backed by artifact evidence",
                "root-cause mapping",
                "exact source modules, prompts, or validators",
                "prioritized fix recommendations",
                "Follow-up turns",
                "concisely",
                "read-only inspection only",
            ],
        );
    }

    /// The phrases the plan and specification contracts pin, copied here as
    /// independent literals so this check cannot pass by recomputing either
    /// prompt.
    const PLAN_AND_SPEC_PINNED_PHRASES: &[&str] = &[
        "Interview the user to align on core architectural and product direction.",
        "For a code-related request",
        "complete read-only repository reconnaissance before you ask your first question",
        "The **frontier** contains only unsettled decisions",
        "Keep each round short (1 to 3 critical questions maximum)",
        "Automated tests apply only to executable source code",
        "# <the goal in one line>",
        "## 4. Open Questions",
        "call `finish_plan` tool immediately",
        "Downstream retry recovery.",
        "Convert the upstream plan into a technical specification without prompting the user.",
        "## 1. Problem Statement",
        "### Module Architecture",
        "### Test Seams",
        "## 6. Out of Scope",
        "## 7. Deferred Items & Operational Risks",
        "The document must match this template exactly",
        "Rules for the document:",
        "finish_spec",
    ];

    /// The phrases the review contract pins, copied here as independent
    /// literals for the same reason.
    const REVIEW_PINNED_PHRASES: &[&str] = &[
        "Audit the completed ticket queue against the technical specification and test design blueprint",
        "## Pre-Flight Audit Scorecard",
        "keeper_coverage",
        "sediment_and_coupling",
        "inferred_assumptions",
        "boundary_matrix",
        "code_and_scope",
        "Audit executable source-code behavior only",
        "Evaluate the boundary matrix for executable source-code behavior only",
        "start from `tools.diff()` as your primary view of the change set",
        "finish_review",
    ];

    /// Contract and invariant check: the diagnostic prompt shares no pinned
    /// phrase with the plan, specification or review prompts, and those three
    /// prompts still open, name their templates and close on the same literals
    /// they did before the diagnostic module existed.
    #[test]
    fn when_diagnostic_prompt_is_compared_given_plan_spec_and_review_contracts_then_avoids_all_pinned_phrases()
     {
        for pinned in PLAN_AND_SPEC_PINNED_PHRASES
            .iter()
            .chain(REVIEW_PINNED_PHRASES.iter())
        {
            assert!(
                !DIAGNOSE_SYSTEM_PROMPT.contains(pinned),
                "the diagnostic prompt must not reuse the pinned phrase {pinned:?}"
            );
        }

        assert!(
            PLAN_SYSTEM_PROMPT.starts_with(
                "Interview the user to align on core architectural and product direction."
            ),
            "the plan prompt must keep its opening marker"
        );
        for heading in ["# <the goal in one line>", "## 4. Open Questions"] {
            assert!(
                PLAN_SYSTEM_PROMPT.contains(heading),
                "the plan prompt must keep its {heading:?} heading"
            );
        }
        assert!(
            SPEC_SYSTEM_PROMPT
                .starts_with("Convert the upstream plan into a technical specification without prompting the user."),
            "the specification prompt must keep its opening marker"
        );
        for heading in [
            "## 3. User Stories & Acceptance Criteria",
            "## 7. Deferred Items & Operational Risks",
        ] {
            assert!(
                SPEC_SYSTEM_PROMPT.contains(heading),
                "the specification prompt must keep its {heading:?} heading"
            );
        }
        assert!(
            REVIEW_SYSTEM_PROMPT.starts_with(
                "Audit the completed ticket queue against the technical specification and test design blueprint"
            ),
            "the review prompt must keep its opening marker"
        );
        assert!(
            REVIEW_SYSTEM_PROMPT.ends_with(
                "Always end by calling `finish_review`; never end your turn with a plain reply."
            ),
            "the review prompt must keep its closing handoff marker"
        );
        for field in [
            "keeper_coverage",
            "sediment_and_coupling",
            "inferred_assumptions",
            "boundary_matrix",
            "code_and_scope",
        ] {
            assert!(
                REVIEW_SYSTEM_PROMPT.contains(field),
                "the review prompt must keep its {field:?} scorecard field"
            );
        }
    }

    /// A digest comfortably larger than the 16 KiB (16,384-byte) script output
    /// cap the diagnostic prompt names, with a known closing line so a
    /// truncating renderer would be visible.
    fn oversized_digest() -> String {
        let mut digest = String::from("# Oversized corpus digest\n\n");
        while digest.len() < 20_000 {
            digest.push_str("- step retried after a tool timeout\n");
        }
        digest.push_str("trailing-marker-9f3a\n");
        digest
    }

    /// Edge-case table over the digest argument: a Markdown digest with
    /// headings, a fence and a trailing newline survives byte for byte, an
    /// empty digest still renders a kickoff that names the target without
    /// inventing placeholder text, and a digest past the script output cap is
    /// embedded verbatim in full.
    #[test]
    fn when_kickoff_is_rendered_given_target_and_digest_then_names_target_and_embeds_digest_verbatim()
     {
        let markdown_digest = String::from(
            "# Session .ejaj/2024-05-01T101112\n\n\
             ## Findings\n\n\
             ```json\n{\"phase\": \"code\", \"retries\": 2}\n```\n\n\
             - step 7 retried the write binding\n",
        );
        let oversized = oversized_digest();
        assert!(
            oversized.len() > 16 * 1024,
            "the maximum-limit row must exceed the 16 KiB cap"
        );

        let cases: [(&str, &str, &str); 3] = [
            (
                "markdown digest",
                "the current run corpus",
                markdown_digest.as_str(),
            ),
            (
                "oversized digest",
                "the code phase of ticket 01",
                oversized.as_str(),
            ),
            ("empty digest", "session .ejaj/2024-05-01T101112", ""),
        ];

        for (case, target, digest) in cases {
            let kickoff = diagnostic_kickoff(target, digest);
            assert!(
                !kickoff.trim().is_empty(),
                "{case}: the kickoff must render text"
            );
            assert!(
                kickoff.contains(target),
                "{case}: the kickoff must name the target label {target:?}"
            );
            if digest.is_empty() {
                for invented in [
                    "<digest>",
                    "[digest]",
                    "(none)",
                    "No digest",
                    "no digest",
                    "digest omitted",
                    "empty digest",
                    "digest unavailable",
                    "N/A",
                ] {
                    assert!(
                        !kickoff.contains(invented),
                        "{case}: an empty digest must not invent placeholder text: {invented:?}"
                    );
                }
            } else {
                assert!(
                    kickoff.contains(digest),
                    "{case}: the kickoff must embed the supplied digest verbatim"
                );
                assert!(
                    kickoff.len() >= digest.len(),
                    "{case}: the kickoff must not shrink the supplied digest"
                );
            }
        }

        let rendered = diagnostic_kickoff("the current run corpus", &markdown_digest);
        for furniture in ["# Session .ejaj/2024-05-01T101112", "## Findings"] {
            assert!(
                rendered.contains(furniture),
                "the Markdown digest must survive byte for byte: {furniture:?}"
            );
        }
        assert!(
            rendered.matches("```").count() >= 2,
            "the fenced block in the digest must survive both of its fences"
        );

        let oversized_rendered =
            diagnostic_kickoff("the code phase of ticket 01", &oversized_digest());
        assert!(
            oversized_rendered.contains("trailing-marker-9f3a"),
            "an oversized digest must be embedded in full, not truncated"
        );
        assert!(
            !oversized_rendered.contains("script output truncated"),
            "the kickoff builder must impose no cap on the digest"
        );
    }
}
