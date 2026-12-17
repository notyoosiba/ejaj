# Proposal 34B: Optional `LLM_JEFF_*` Configuration and Parallel Batch `DecisionRunner` (`src/llm/factory.rs`, `src/config.rs`, `tests/config_cli.rs`)

## Problem

With `src/llm/decisions.rs` defining `prepare_decisions`, `decode_decisions`, `DecisionRunner`, and `DecisionHandle`, `Config` needs optional `LLM_JEFF_*` environment resolution, startup validation, and a bounded parallel `DecisionRunner` backed by `Config`'s `Arc<dyn api::Transport>`.

---

## Guardrails for Existing `ejaj` Tests & Architecture

- **Zero drift when `LLM_JEFF_*` is unset (`src/config.rs`, `tests/config_cli.rs`):**
  - When both `LLM_JEFF_URL` and `LLM_JEFF_MODEL` are unset or blank, `jeff` resolves to `None` in every `AGENT_MODE` (`mid`, `giga`, `hybrid`).
  - Keep `Config::describe()` startup banners (`tests/config_cli.rs:206-222`), `Config::active_provider_models`, `ROUTE_PHASES`, and zero-key `ejaj --metrics` completely unchanged.
- **Strict startup validation when `LLM_JEFF_*` is partially or insecurely set:**
  - Half-configured (only one of `LLM_JEFF_URL` and `LLM_JEFF_MODEL` set) -> fatal error `"The jeff provider is half-configured: {missing} is not set. Set it, or unset the other one."`
  - Remote `https://` `LLM_JEFF_URL` without `LLM_JEFF_API_KEY` unless `LLM_JEFF_AUTH=none` -> fatal remote-key error in `Config::validate` naming `LLM_JEFF_API_KEY` and `LLM_JEFF_AUTH=none`.
- **Enforce Clippy complexity (`<= 15`), `secret_guard`, and `test_titles` (`tests/test_titles.rs`):**
  - Every `#[test]` in `src/llm/factory.rs` and `src/config.rs` is audited by `tests/test_titles.rs`: use `when_<action>_given_<context>_then_<outcome>`, avoid all `INTERNAL_IDENTIFIERS`, and never put `new`, `with_giga`, or `with_jeff` in any `when_configuring_*` test title.
  - Never place a key-shaped token (`>= 24` chars after `sk-`) in any tracked file; do not add automated tests for `TODO.md` or `.env.example`.

---

## Proposed Design

### 1. Optional `LLM_JEFF_*` Resolution (`src/llm/factory.rs`)

1. Add `pub fn missing_jeff_variable(url: Option<&str>, model: Option<&str>) -> Option<&'static str>` mirroring `missing_giga_variable`: returns `None` when both are absent/blank or both are non-blank, and `Some("LLM_JEFF_URL")` / `Some("LLM_JEFF_MODEL")` when only one is set.
2. Add `pub fn jeff_from_environment(environment: Environment<'_>) -> Result<Option<ProviderSettings>, String>` and `pub fn jeff_from_env() -> Result<Option<ProviderSettings>, String>`:
   - Validate optional `LLM_JEFF_INPUT_PRICE_PER_MILLION_USD`, `LLM_JEFF_CACHED_INPUT_PRICE_PER_MILLION_USD`, and `LLM_JEFF_OUTPUT_PRICE_PER_MILLION_USD` via `token_price`.
   - Resolve `LLM_JEFF_URL`, `LLM_JEFF_MODEL`, `LLM_JEFF_API_KEY`, and `LLM_JEFF_AUTH` into `Option<ProviderSettings>` (`None` when URL/model are unset).
3. Update the comment in `.env.example` above `LLM_JEFF_URL` so it no longer says *"not yet wired into Config::from_env"*.

### 2. `Config` Integration & Parallel Batch `DecisionRunner` (`src/config.rs`)

1. Add `jeff: Option<llm::factory::ProviderSettings>` to `Config`:
   - `Config::from_environment`: check `missing_jeff_variable` first (returning the half-configured error), then resolve `jeff_from_environment(environment)?`.
   - `Config::new`: initialize `jeff: None`.
   - `Config::validate` & `missing_key_message`: when `let Some(ref jeff) = self.jeff`, run `self.validate_role(jeff, "jeff")` with hint `"Set LLM_JEFF_API_KEY, or set LLM_JEFF_AUTH=none for a keyless endpoint."`
2. Add builder and accessors on `Config`:
   - `pub fn with_jeff(mut self, url: impl Into<String>, model: impl Into<String>, api_key: Option<String>) -> Config`
   - `pub fn has_jeff(&self) -> bool` (`self.jeff.is_some()`)
   - `pub fn jeff_input_price(&self) -> Option<f64>`
   - `pub fn decision_handle(&self) -> Option<llm::decisions::DecisionHandle>`
3. Implement `DecisionRunner` for `Config`'s `jeff` settings + `Arc<dyn api::Transport>`:
   - Execute `states` in parallel via `std::thread::scope` using at most `MAX_CONCURRENT_DECISIONS = 8` worker threads, sending one `prepare_decisions` request per item through `transport.send` (no automatic retry on HTTP `504`) and returning aligned `Vec<Result<DecisionResponse, String>>` so a single item failure never discards sibling results.

### 3. Tracker & Test Coverage

- `src/llm/factory.rs` & `src/config.rs`: caller-intent unit tests for unset `LLM_JEFF_*`, half-configured rejection, valid `LLM_JEFF_*` pricing/auth resolution, and parallel `decision_handle()` batch execution where one failing item preserves sibling answers.
- `tests/config_cli.rs`: black-box startup tests for half-configured `LLM_JEFF_*`, remote `https://` missing `LLM_JEFF_API_KEY`, `LLM_JEFF_AUTH=none` acceptance, and unchanged startup banner.
- Mark `T46` as `[x]` in `TODO.md`.

---

## Affected Files

- `src/llm/factory.rs`
- `src/config.rs`
- `tests/config_cli.rs`
- `.env.example`
- `TODO.md`

## Verification

```bash
cargo test --lib llm::factory && cargo test --lib config && cargo test --test config_cli && cargo test --test secret_guard && cargo test --test test_titles && cargo clippy --all-targets -- -D warnings
```
