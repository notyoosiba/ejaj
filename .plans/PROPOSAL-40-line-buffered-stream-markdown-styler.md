# Proposal 40: Block-Buffered `termimad` Output Printer for Narration and Harness Markdown (`src/status.rs`, `src/pipeline.rs`, `src/main.rs`)

## Problem

1. **Harness Markdown and reports bypass `termimad` completely.**
   `termimad` (`tokyo_night_skin`, `src/status.rs:633`) is wired only to
   `status::agent_text` (`src/status.rs:496`, called at
   `src/loops/agent.rs:1324`). Every other Markdown or structured text block on
   stdout goes through `OutputCoordinator::stdout_log` (`OutputKind::Log` with
   `MessageContext::Plain`), whose renderer (`render_log`, `src/status.rs:405`)
   only colours a leading `[INFO]`, `[WARN]`, or `[ERROR]` tag. As a result,
   triage stop reports (`src/pipeline.rs:969`, `979`), the final change summary
   (`src/pipeline.rs:1557`, `2337-2343`), the `--metrics` scorecard
   (`src/main.rs:416`), and stage banners dump as unstyled walls of raw
   Markdown (`#`, `##`, `**...**`, `| ... |` tables).

2. **Narration renders once per complete reply without an incremental seam.**
   `markdown_agent_text` (`src/status.rs:671`) hands the whole reply to
   `tokyo_night_skin().text(content, None)` in one call. Note that the wire
   layer does not stream today (`Transport::send` in `src/api.rs:378` returns
   one complete `RawResponse`, and `LlmProvider::decode` in `src/llm/mod.rs:116`
   decodes one complete JSON body in `src/llm/anthropic.rs:160-171` and
   `src/llm/responses_api.rs:384-386`).

This proposal switches narration and harness Markdown rendering to a
block-buffered `termimad` printer (`push` / `finish`) with **zero new crate
dependencies**, preserving the full Tokyo Night `MadSkin` palette (`**bold**`,
`*italic*`, `` `code` ``, 3-tier headings, lists, and tables) while fixing the
unstyled harness outputs immediately.

Scope honesty: with today's synchronous `RawResponse` providers, agent
narration still prints once per reply. True token/block streaming while the
model generates requires `stream: true` and SSE delta parsing in `src/api.rs`,
`src/llm/`, and `src/loops/agent.rs`, which remains future work.

---

## Stdout Operations Inventory & Scope

Every stdout call site in `src/` falls into one of three categories:

### 1. In scope for `termimad` (`tokyo_night_skin` via `TermimadPrinter`)

| Output | Call site(s) | Current route | New terminal route | Non-terminal (`terminal = false`) |
| --- | --- | --- | --- | --- |
| Agent narration | `src/loops/agent.rs:1324-1325` | `status::agent_text` -> `OutputKind::Narration` | `TermimadPrinter` (`tokyo_night_skin`) | `plain_agent_text` (`# ` prefix, unchanged) |
| Triage stop reports | `src/pipeline.rs:969`, `979` (`to_blocked_markdown`, `to_markdown`) | `stdout_log` (`OutputKind::Log` / `Plain`) | `stdout_markdown` -> `TermimadPrinter` | Verbatim unprefixed Markdown |
| Final change summary | `src/pipeline.rs:1557`, `2337-2343` (`emit_summary`) | `stdout(OutputKind::Log, ...)` (`Plain`) | `stdout_markdown` (`OutputKind::Log` / `Markdown`) | Verbatim unprefixed canonical bytes |
| Offline `--metrics` scorecard | `src/main.rs:416` (`render_corpus_report`) | `stdout_log` (`OutputKind::Log` / `Plain`) | `stdout_markdown` -> `TermimadPrinter` | Verbatim unprefixed Markdown |
| Stage banners | `src/pipeline.rs:632, 719, 805, 924, 1033, 1192, 1204, 1255, 1341` | `stdout_log("\n=== ... ===\n")` | `stdout_markdown` -> `TermimadPrinter` (`ORDINARY_FG`) | Verbatim `=== ... ===` text |

Routing `stdout_markdown` as `(OutputKind::Log, MessageContext::Markdown)`
inside `OutputCoordinator` preserves `OutputKind::Log` semantics (required by
`when_emitting_summary_given_validated_answer_then_preserves_canonical_bytes_once`
at `src/pipeline.rs:2512`) and uses `self.sink.stdout_is_terminal()` so every
`RecordingSink::default()` test (`terminal == false`) keeps receiving exact
plain bytes.

### 2. Tagged & diagnostic logs (`stdout_log`, `elapsed_log`, `stderr_log`)

- Call sites: `src/main.rs:192` (`[INFO] ...`), `src/pipeline.rs:1273`, `1452`,
  `2356`, `src/orchestrator.rs:1298`, `1305`, `1320`, `1447`, `1502`, and
  `elapsed_log` (`src/status.rs:1100`).
- Current contract (`render_log`, `src/status.rs:405-421`): paints only a
  leading `[INFO]` / `[WARN]` / `[ERROR]` tag in SGR `36`/`33`/`31` and leaves
  the rest of the line unstyled; unrecognized tags (`[DEBUG] ...`) stay
  completely unstyled even on a terminal (`src/status.rs:3814-3828`).
- These remain on `render_log` so the pinned byte-exact assertions in
  `src/status.rs:3773-3863` and `4054-4096` stay valid. (Note: if `termimad`
  styling of inline spans inside `[INFO]` bodies—such as backticks in
  ``[INFO] transition gate `{command}` passed`` at `src/pipeline.rs:1273`—is
  desired later, it requires updating the 5 terminal assertions at
  `src/status.rs:3777, 3848, 3859, 4060, 4093`.)

### 3. Machine-formatted cyan echoes & transient status (not Markdown)

- **Tool-call lines (`OutputKind::ToolCall`, `src/loops/agent.rs:1087`)** and
  **`#thinking` reports (`thinking_log`, `src/loops/agent.rs:697`)**: painted
  verbatim in `TOOL_CALL_FG` (`#7dcfff`) via `render_cyan`
  (`src/status.rs:347-353`). They must not pass through `termimad`, which would
  misinterpret `*`, `_`, `#`, or `` ` `` in shell commands and model IDs.
- **Transient status row (`Status::set` / `Status::erase`,
  `src/status.rs:722, 755`)**: single-row `\r\x1b[K` label (`code... [mid] ...`);
  unchanged.

---

## Guardrails for Existing `ejaj` Tests & Output Contracts

- **The non-terminal narration contract is preserved verbatim.**
  `plain_agent_text` (`src/status.rs:535`) prefixes every non-empty line with
  `# ` and emits no escape sequences. Its 6 pinned tests
  (`src/status.rs:1488-1558`) must keep passing unchanged. Do **not** replace
  `plain_agent_text` with `MadSkin::no_style()`.
- **The non-terminal harness report contract is preserved verbatim.**
  `RecordingSink::default()` (`stdout_is_terminal() == false`) and piped
  runs (`ejaj ... | cat`) receive unprefixed, ANSI-free bytes for triage
  reports, `emit_summary` (`src/pipeline.rs:2500-2585`), `--metrics`, and
  `"=== Ticket queue ==="` banners (`tests/pipeline.rs:9092, 10485, 10733`).
- **Existing `termimad` / Tokyo Night narration tests stay green.**
  `src/status.rs:1564-1920` and `narration_and_untagged_logs_stay_unstyled_on_a_terminal_stdout`
  (`src/status.rs:3626`) remain intact; `tokyo_night_skin().text(..., None)`
  already leaves width as `None` (no line-wrapping of long URLs or commands).
- **Single-terminator contract.**
  `render_agent_text` and `stdout_markdown` payloads are framed by
  `OutputCoordinator::write` (`format!("{separator}{payload}\n")`,
  `src/status.rs:1188`). `TermimadPrinter` must not leave an extra trailing `\n`
  on rendered output, and callers that pass trailing-newline artifacts
  (`src/pipeline.rs:969, 979` via `to_blocked_markdown` / `to_markdown`,
  `emit_summary` at `2341`, `src/main.rs:416`) normalize the single trailing
  LF before coordinator framing.
- **No state is read from `.ejaj/`.**
  (`AGENTS.md`; offline `--metrics` reading `.ejaj/` metrics files is already
  an explicit `AGENTS.md` exception.)
- **The crate stays warning-free** under
  `cargo clippy --all-targets -- -D warnings`, respecting
  `cognitive-complexity-threshold = 15` (`.clippy.toml`, `Cargo.toml`,
  `tests/guidance.rs`).

---

## Proposed Design

### 1. Dependencies (`Cargo.toml`)

- **No new crates added.** `termimad = "0.35.5"` stays in `Cargo.toml`, keeping
  both `MadSkin` and `termimad::crossterm::style` for `render_cyan` and
  `render_log`.

### 2. `TermimadPrinter`: block-buffered `MadSkin` wrapper (`src/status.rs`)

A private helper inside `src/status.rs` wraps `tokyo_night_skin()` behind an
incremental `push(chunk)` / `finish()` API:

- **Buffer & state:**
  - `skin: MadSkin` (from `tokyo_night_skin()`)
  - `pending_line: String` (partial line awaiting `\n`, so ```` ``` ````
    fences split across chunks are recognized accurately)
  - `block_buf: String` (current Markdown block awaiting a flush boundary)
  - `in_code_block: bool` (toggled on fence lines starting with ```` ``` ````
    that are not single-line inline ```` ```...``` ```` spans)
  - `out: String` (or generic `W: Write` / sink adapter when future streaming
    arrives)
  - `pending_blank_lines: usize` (tracks blank-line separators between blocks
    so embedded `\n\n` and multiple blank lines survive parity with
    whole-block `MadSkin::text(..., None)`)
- **Flush rules:**
  1. `push(&mut self, chunk: &str)` advances line-by-line into `pending_line`.
  2. When `\n` completes a line:
     - If the line toggles `in_code_block`, append it to `block_buf` and keep
       buffering until the fence closes.
     - Outside a code block, if the line is blank (`trimmed.is_empty()`):
       - Flush `block_buf` (if non-empty) through `self.skin.text(&block, None)`
         with its single trailing `\n` stripped, emitting any pending blank
         lines between blocks.
       - Increment blank-line separator count (do not emit leading/trailing
         empty noise at start/end of input, matching `termimad` whole-block
         behavior, or strip leading/trailing blank lines on banners like
         `"\n=== Spec agent ===\n"`).
     - Otherwise append the line to `block_buf`.
  3. `finish(&mut self)` processes any trailing partial `pending_line` and
     flushes any remaining `block_buf` through `self.skin.text(&block, None)`
     (trailing `\n` stripped), returning empty `""` for empty/whitespace-only
     input.
- **Complexity budget (`cognitive_complexity <= 15`):**
  Decompose line classification (`is_fence_toggle`), block flushing
  (`flush_block`), and `push` / `finish` into small focused functions so no
  function approaches the Clippy threshold of 15.

### 3. `render_markdown` and `OutputCoordinator::stdout_markdown` (`src/status.rs`)

- Extract `render_markdown(content: &str, terminal: bool) -> String`:
  - `terminal == true`: push `content` through `TermimadPrinter` and `finish()`.
  - `terminal == false`: return `content.to_string()` verbatim (no `# ` prefix,
    no ANSI).
- Keep `render_agent_text(content: &str, terminal: bool) -> String`:
  - `terminal == true`: push `content` through `TermimadPrinter` and `finish()`
    (same `TermimadPrinter` path as `markdown_agent_text`).
  - `terminal == false`: `plain_agent_text(content)` (`# ` prefix, unchanged).
- Add `MessageContext::Markdown` (alongside `Plain`, `Report`,
  `NoncanonicalReport`) and `OutputCoordinator::stdout_markdown(&mut self, payload: &str) -> io::Result<()>`:
  - Uses `OutputKind::Log` with `MessageContext::Markdown` (spacing uses
    `generic_separator` / `SpacingMarker::Other`, identical to
    `MessageContext::Plain`).
  - In `OutputCoordinator::write` (`src/status.rs:1179`):
    `(OutputKind::Log, MessageContext::Markdown) => render_markdown(payload, terminal)`.

### 4. Harness call-site updates (`src/pipeline.rs`, `src/main.rs`)

- `src/pipeline.rs:969`: `status::shared().stdout_markdown(report.to_blocked_markdown(set).trim_end_matches('\n'))`
- `src/pipeline.rs:979`: `status::shared().stdout_markdown(report.to_markdown(set).trim_end_matches('\n'))`
- `src/pipeline.rs:2342` (`emit_summary`): `coordinator.stdout_markdown(payload)`
- `src/pipeline.rs:632, 719, 805, 924, 1033, 1192, 1204, 1255, 1341` (stage
  banners): `status::shared().stdout_markdown(...)`
- `src/main.rs:416` (`run_metrics`): `status::shared().stdout_markdown(report.trim_end_matches('\n'))`

### 5. Future SSE streaming seam

When `src/api.rs` and `src/llm/` later grow SSE delta parsing, `OutputCoordinator`
will expose a streaming session (handling `Status::clear()`, the leading
kind-transition `separator`, `flush_stderr()`, and `OutputKind::Narration` /
`plain_agent_text` on non-terminal stdout) backed directly by `TermimadPrinter::push`
and `finish`.

---

## Tests

- **Existing tests kept green:**
  - All `plain_narration_*` tests (`src/status.rs:1488-1558`).
  - All existing Tokyo Night terminal narration tests (`src/status.rs:1564-1920`,
    `3626`).
  - All `render_log`, `elapsed_log`, `thinking_log`, and `tool_call` tests
    (`src/status.rs:3750-4200`).
  - All `emit_summary` tests (`src/pipeline.rs:2500-2585`) and queue banner
    tests (`tests/pipeline.rs:9092, 10485, 10733`).
- **New tests (using `when_<action>_given_<context>_then_<outcome>` titles
  without internal function names per `tests/test_titles.rs`):**
  1. `TermimadPrinter` chunk-splitting parity: feeding a reply containing
     headings, `**bold**`, `*italic*`, `` `code` ``, lists, tables, and fenced
     code blocks (including `\n\n` inside a fence and a ```` ``` ```` marker
     split across chunks) matches single-shot `tokyo_night_skin().text(..., None)`.
  2. Trailing-newline & empty-input contract: `finish()` emits `""` on empty
     input and adds no trailing `\n` on single-line or multi-line input.
  3. Harness Markdown coordinator path: on `RecordingSink::new().stdout_terminal(true)`,
     triage Markdown, summary text, and `--metrics` tables/headings render with
     Tokyo Night ANSI styles (`HEADING`, `EMPHASIS`, `CODE`, no background); on
     `RecordingSink::default()` (`terminal = false`), they emit verbatim
     unprefixed bytes with `OutputKind::Log` and no ANSI escapes.

---

## Affected Files

- `src/status.rs` (`TermimadPrinter`, `render_markdown`, `MessageContext::Markdown`,
  `OutputCoordinator::stdout_markdown`, unit tests)
- `src/pipeline.rs` (`blocked_triage_retry`, `emit_summary`, stage banners)
- `src/main.rs` (`run_metrics`)
- `Cargo.toml` (unchanged)

---

## Verification

```bash
cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --all --check
```

Manual terminal check:
- Run an interactive session where triage blocks on `needs-info` or a run
  completes with a summary, and run `cargo run -- --metrics`: headings,
  bold labels, nested lists, and metrics tables render in Tokyo Night colors.
- Run with piped stdout (`ejaj --metrics | cat` / `ejaj ... | cat`): metrics,
  summary, and triage output stay plain unprefixed Markdown without ANSI
  escapes, and agent narration keeps its `# ` prefix without ANSI escapes.
