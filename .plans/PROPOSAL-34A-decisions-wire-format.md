# Proposal 34A: OpenAI Decisions (`POST /v1/decisions`) Wire Module and `DecisionHandle` (`src/llm/decisions.rs`, `src/llm/mod.rs`)

## Problem

`.env.example` documents the optional `LLM_JEFF_*` classifier role speaking the OpenAI Decisions wire format (`POST /v1/decisions`: JSON `state` + typed `predicate` / `choice` / `score` questions -> calibrated probabilities with `$0` output tokens). Before wiring environment settings, `execute_script`'s `tools.decide`, or `--diagnose` corpus triage, `src/llm/` needs a pure, transport-free Decisions encoder/decoder and `DecisionHandle` trait seam.

---

## Guardrails for Existing `ejaj` Tests & Architecture

- **Pure wire module — zero network, environment, or clock access (`src/llm/mod.rs`):**
  - Match the pure `prepare_*` / `decode_*` design of `chat_completions`, `responses_api`, and `anthropic`, operating strictly over `crate::api::{Auth, CallError, Outgoing, RawResponse, TokenUsage}` and `ProviderSettings`.
  - Leave `LlmProvider`, `Mode`, `Config`, and all existing provider modules completely untouched.
- **Pointer-equality `DecisionHandle` for `Capabilities` compatibility:**
  - Wrap `Arc<dyn DecisionRunner>` in `#[derive(Clone)] pub struct DecisionHandle` implementing `Debug` and `Arc::ptr_eq`-based `PartialEq` / `Eq` so structs deriving `#[derive(Debug, Clone, PartialEq, Eq)]` (such as `script::Capabilities`) can hold `Option<DecisionHandle>` cleanly.
- **Enforce Clippy complexity (`<= 15`) and caller-intent test titles (`tests/guidance.rs`, `tests/test_titles.rs`):**
  - Keep every encoding/decoding helper at cognitive complexity `<= 15`.
  - Name every new `#[test]` `when_<action>_given_<context>_then_<outcome>` without banned `INTERNAL_IDENTIFIERS`, and do not add automated tests for `TODO.md`.

---

## Proposed Design

### 1. Decisions Types & Batch Constants (`src/llm/decisions.rs`, `src/llm/mod.rs`)

Declare `pub mod decisions;` in `src/llm/mod.rs` and define in `src/llm/decisions.rs`:

1. `pub const MIN_DECIDE_BATCH_ITEMS: usize = 8;` and `pub const MAX_DECIDE_BATCH_ITEMS: usize = 64;`.
2. `#[derive(Debug, Clone, PartialEq, Eq)] pub enum DecisionQuestion`:
   - `Bool { name: String, instructions: String, true_criteria: String, false_criteria: String }` -> wire `{ "type": "predicate", "name", "instructions": "<instructions>\n\nTrue means: <true_criteria>\nFalse means: <false_criteria>" }`.
   - `Choice { name: String, instructions: String, choices: Vec<(String, String)> }` -> wire `{ "type": "choice", "name", "instructions", "choices": [{ "value", "description" }] }`.
   - `Score { name: String, instructions: String, criteria: Vec<String> }` -> wire `{ "type": "score", "name", "instructions", "levels": [{ "label" }] }`.
3. `#[derive(Debug, Clone, PartialEq)] pub enum DecisionAnswer`:
   - `Bool { probability: f64 }`
   - `Choice { choice: String, confidence: f64, probabilities: BTreeMap<String, f64> }`
   - `Score { score: u32, confidence: f64 }`
4. `#[derive(Debug, Clone, PartialEq)] pub struct DecisionResponse { pub answers: BTreeMap<String, DecisionAnswer>, pub usage: TokenUsage }`.
5. `pub trait DecisionRunner: Send + Sync { fn decide_batch(&self, states: &[serde_json::Value], questions: &[DecisionQuestion]) -> Vec<Result<DecisionResponse, String>>; }` and `pub struct DecisionHandle(Arc<dyn DecisionRunner>)` with `pub fn new(runner: Arc<dyn DecisionRunner>) -> Self` and `pub fn decide_batch(&self, ...)`.

### 2. Pure `prepare_decisions` & `decode_decisions` (`src/llm/decisions.rs`)

1. `pub fn prepare_decisions(settings: &ProviderSettings, state: &serde_json::Value, questions: &[DecisionQuestion]) -> Outgoing`:
   - Builds `{ "model": settings.model, "input": serde_json::to_string(state).unwrap_or_else(|_| "null".to_string()), "questions": [...] }` with `url: settings.url.clone()` and `auth: settings.auth()` (`Auth::Bearer` or `Auth::None`).
2. `pub fn decode_decisions(raw: RawResponse, questions: &[DecisionQuestion]) -> Result<DecisionResponse, CallError>`:
   - Non-2xx HTTP status or nested `error` object -> `CallError::Api { status: raw.status, message }`.
   - Non-JSON / non-object body -> `CallError::Transport` or `CallError::Malformed` consistent with sibling providers; `type == "refusal"` or missing/type-mismatched answers for any requested `DecisionQuestion` -> `CallError::Malformed`.
   - Decodes `predicate` (`probability`), `choice` (`choice`, `confidence`, `probabilities`), and `score` (`score`, `confidence`), plus tolerant `usage.input_tokens` into `TokenUsage { input_tokens, ..TokenUsage::default() }`.

### 3. Tracker & Unit Test Coverage

- Add caller-intent unit tests in `src/llm/decisions.rs` covering:
  - `prepare_decisions` request body and `Auth::Bearer` / `Auth::None` headers across `Bool`, `Choice`, and `Score` questions.
  - `decode_decisions` for valid multi-question responses + `usage.input_tokens`, `type == "refusal"` rejection, missing/mismatched question answers, and non-2xx / `504` API errors.
  - `DecisionHandle` clone + pointer equality and batch delegation through a fake `DecisionRunner`.
- Mark `T45` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/llm/mod.rs`
- `src/llm/decisions.rs`
- `TODO.md`

## Verification

```bash
cargo test --lib llm::decisions && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
