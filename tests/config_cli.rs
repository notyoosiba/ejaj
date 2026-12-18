//! Binary-boundary startup tests for the canonical mid/giga configuration.
//!
//! Every case starts the real `ejaj` executable in its own empty scratch
//! directory with a cleared environment, so no `.env` and no ambient provider
//! variable can leak into the test. Standard input is closed and no REPL line is
//! ever supplied, so startup reaches its description (or its fatal diagnostic)
//! without making a provider call.
//!
//! The old `worker`/`architect` role names and the old generic provider
//! variables are exercised here as rejected input, never as aliases: the
//! canonical `mid`, `giga` and `hybrid` names are the only configuration the
//! binary accepts.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The real binary Cargo built for this integration test.
const BINARY: &str = env!("CARGO_BIN_EXE_ejaj");

const MID_URL: &str = "http://mid.test/v1/chat/completions";
const MID_MODEL: &str = "mid-model";
const GIGA_URL: &str = "http://giga.test/v1/responses";
const GIGA_MODEL: &str = "giga-model";
const MID_HTTPS: &str = "https://mid.test/v1/chat/completions";
const GIGA_HTTPS: &str = "https://giga.test/v1/responses";
const JEFF_HTTPS: &str = "https://jeff.test/v1/decisions";
const JEFF_MODEL: &str = "jeff-model";
const SMOLL_URL: &str = "https://smoll.test/v1/messages";
const SMOLL_MODEL: &str = "smoll-model";
const SMOLL_DEFAULT_URL: &str = "https://api.anthropic.com/v1/messages";

/// A unique empty directory that disappears when the test ends.
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new() -> Scratch {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ejaj-config-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&path).expect("the scratch directory is created");
        Scratch { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// One startup's complete observation: the exit status and both streams.
struct Run {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The fatal lines, exactly as the process wrote them.
    fn error_lines(&self) -> Vec<&str> {
        self.stderr
            .lines()
            .filter(|line| line.trim_start().starts_with("[ERROR]"))
            .collect()
    }

    fn assert_success(&self) {
        assert!(
            self.status.success(),
            "startup failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
            self.status.code(),
            self.stdout,
            self.stderr
        );
    }

    fn assert_reports(&self, expected: &str) {
        assert!(
            self.stdout.contains(expected),
            "missing startup description `{expected}`\nstdout:\n{}",
            self.stdout
        );
    }
}

/// Start the real binary once, with only the supplied environment variables
/// after a full clear, in a fresh directory and with closed stdin.
fn start(envs: &[(&str, &str)]) -> Run {
    let scratch = Scratch::new();
    start_in(&scratch, envs, &[])
}

/// Start the real binary once in a fresh isolated directory and with the
/// supplied command-line arguments.
fn start_with_args(envs: &[(&str, &str)], args: &[&str]) -> Run {
    let scratch = Scratch::new();
    start_in(&scratch, envs, args)
}

/// Start the real binary in one prepared scratch directory: the environment is
/// cleared down to PATH, HOME and TERM, stdin is closed, and only the supplied
/// arguments are passed.
fn start_in(scratch: &Scratch, envs: &[(&str, &str)], args: &[&str]) -> Run {
    let mut command = Command::new(BINARY);
    command
        .current_dir(scratch.path())
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
        )
        .env("HOME", scratch.path())
        .env("TERM", "dumb")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in envs {
        command.env(name, value);
    }

    let output = command.output().expect("the ejaj binary starts");
    Run {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Give one scratch directory a .env whose duplicate key would be reported if
/// the process loaded it, so a diagnostic failure can prove validation ran
/// first.
fn duplicate_dotenv_key(scratch: &Scratch) {
    fs::write(scratch.path().join(".env"), "PROBE=first\nPROBE=second\n")
        .expect("the probe .env is written");
}

/// Assert the one-line fatal contract for an unsuccessful startup.
fn assert_one_error(run: &Run) -> &str {
    assert_eq!(
        run.status.code(),
        Some(1),
        "startup must exit 1\nstdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    let errors = run.error_lines();
    assert_eq!(
        errors.len(),
        1,
        "startup must print exactly one [ERROR] line\nstderr:\n{}",
        run.stderr
    );
    errors[0]
}

/// The required Smoll coordinates, added to a startup that intends to exercise
/// some other behavior.
fn smoll_environment() -> Vec<(&'static str, &'static str)> {
    vec![
        ("LLM_SMOLL_MODEL", SMOLL_MODEL),
        ("LLM_SMOLL_API_KEY", "sk-smoll"),
    ]
}

/// The given startup variables plus a complete Smoll block.
fn with_smoll(envs: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    envs.iter().copied().chain(smoll_environment()).collect()
}

/// Start once with a complete Smoll block supplied, so the case can reach the
/// behavior it is actually about.
fn start_with_smoll(envs: &[(&'static str, &'static str)]) -> Run {
    start(&with_smoll(envs))
}

/// The existing mode requirements, with no Smoll values: mid needs nothing,
/// giga and hybrid need both giga coordinates.
fn mode_requirements(mode: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut envs = vec![("AGENT_MODE", mode)];
    if mode != "mid" {
        envs.push(("LLM_GIGA_URL", GIGA_URL));
        envs.push(("LLM_GIGA_MODEL", GIGA_MODEL));
    }
    envs
}

/// Every canonical variable in one complete environment block.
fn full_environment(mode: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("AGENT_MODE", mode),
        ("LLM_MID_URL", MID_HTTPS),
        ("LLM_MID_MODEL", MID_MODEL),
        ("LLM_MID_API_KEY", "sk-mid"),
        ("LLM_MID_AUTH", "bearer"),
        ("LLM_MID_REASONING_EFFORT", "max"),
        ("LLM_GIGA_URL", GIGA_HTTPS),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
        ("LLM_GIGA_API_KEY", "sk-giga"),
        ("LLM_GIGA_AUTH", "bearer"),
        ("LLM_GIGA_REASONING_EFFORT", "low"),
    ]
}

fn mid_description() -> String {
    format!(
        "mode mid: plan/spec/tickets/triage/code/review -> chat-completions ({MID_MODEL}), summary -> anthropic-messages ({SMOLL_MODEL})"
    )
}

fn giga_description() -> String {
    format!(
        "mode giga: plan/spec/tickets/triage/code/review -> responses ({GIGA_MODEL}), summary -> anthropic-messages ({SMOLL_MODEL})"
    )
}

fn hybrid_description() -> String {
    format!(
        "mode hybrid: plan/spec/tickets/triage/review -> responses ({GIGA_MODEL}), code -> chat-completions ({MID_MODEL}), summary -> anthropic-messages ({SMOLL_MODEL})"
    )
}

/// Core entry-point behavior: each canonical mode starts, reports its own mode
/// and its resolved protocol/model routing, and mixed case is normalized.
#[test]
fn when_starting_given_canonical_provider_environment_then_reports_resolved_configuration() {
    let mid = start_with_smoll(&[
        ("AGENT_MODE", "  MiD  "),
        ("LLM_MID_URL", MID_URL),
        ("LLM_MID_MODEL", MID_MODEL),
    ]);
    mid.assert_success();
    mid.assert_reports(&mid_description());

    let giga = start_with_smoll(&[
        ("AGENT_MODE", "GIGA"),
        ("LLM_GIGA_URL", GIGA_URL),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]);
    giga.assert_success();
    giga.assert_reports(&giga_description());

    let hybrid = start_with_smoll(&[
        ("AGENT_MODE", "HyBrId"),
        ("LLM_MID_URL", MID_URL),
        ("LLM_MID_MODEL", MID_MODEL),
        ("LLM_GIGA_URL", GIGA_URL),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]);
    hybrid.assert_success();
    hybrid.assert_reports(&hybrid_description());
}

/// Edge-case table: the old role names are not modes. Each fails the same way
/// with exit 1, exactly one error line, the trimmed value and canonical
/// guidance.
#[test]
fn when_starting_given_legacy_mode_then_rejects_it_with_one_error_line() {
    for raw in ["worker", "architect", " worker ", " ARCHITECT "] {
        let run = start_with_smoll(&[("AGENT_MODE", raw)]);
        let error = assert_one_error(&run);
        let trimmed = raw.trim();

        assert!(
            error.contains("use mid, giga or hybrid"),
            "missing canonical mode guidance: {error}"
        );
        assert!(
            error.contains(&format!("AGENT_MODE=\"{trimmed}\"")),
            "the trimmed value {trimmed:?} is missing: {error}"
        );
        assert!(
            error.contains("not recognised"),
            "the value must be rejected as unknown: {error}"
        );
    }
}

/// Malformed/invalid payload: any other nonblank mode value takes the same
/// fatal path, and the trimmed value is the one reported.
#[test]
fn when_starting_given_unknown_nonblank_mode_then_rejects_it_with_one_error_line() {
    for raw in ["mystery", "  deepseek  ", "midi"] {
        let run = start_with_smoll(&[("AGENT_MODE", raw)]);
        let error = assert_one_error(&run);
        let trimmed = raw.trim();

        assert!(
            error.contains("use mid, giga or hybrid"),
            "missing canonical mode guidance: {error}"
        );
        assert!(
            error.contains(&format!("AGENT_MODE=\"{trimmed}\"")),
            "the trimmed value {trimmed:?} is missing: {error}"
        );
    }
}

/// Contract: old generic and old architect variables are never read as
/// fallbacks. They cannot override mid defaults, satisfy the giga requirement,
/// or satisfy an https endpoint's key or auth requirement.
#[test]
fn when_configuring_given_legacy_provider_variables_then_ignores_them() {
    let generic = start_with_smoll(&[
        ("AGENT_MODE", "mid"),
        (
            "LLM_PROVIDER_URL",
            "https://legacy.test/v1/chat/completions",
        ),
        ("LLM_MODEL", "legacy-model"),
        ("LLM_API_KEY", "legacy-key"),
        ("LLM_AUTH", "none"),
        ("LLM_REASONING_EFFORT", "max"),
    ]);
    generic.assert_success();
    assert!(
        generic.stdout.contains("chat-completions (local-model)"),
        "old generic variables must not override the mid defaults\nstdout:\n{}",
        generic.stdout
    );

    let architect_ignored = start_with_smoll(&[
        ("AGENT_MODE", "mid"),
        ("LLM_ARCHITECT_URL", "https://legacy.test/v1/responses"),
        ("LLM_ARCHITECT_MODEL", "legacy-giga-model"),
        ("LLM_ARCHITECT_API_KEY", "legacy-key"),
        ("LLM_ARCHITECT_AUTH", "none"),
        ("LLM_ARCHITECT_REASONING_EFFORT", "max"),
    ]);
    architect_ignored.assert_success();
    assert!(
        architect_ignored
            .stdout
            .contains("chat-completions (local-model)"),
        "old architect variables must not configure mid\nstdout:\n{}",
        architect_ignored.stdout
    );

    for mode in ["giga", "hybrid"] {
        let run = start_with_smoll(&[
            ("AGENT_MODE", mode),
            ("LLM_ARCHITECT_URL", GIGA_URL),
            ("LLM_ARCHITECT_MODEL", GIGA_MODEL),
            ("LLM_ARCHITECT_API_KEY", "legacy-key"),
            ("LLM_ARCHITECT_AUTH", "none"),
        ]);
        let error = assert_one_error(&run);

        assert!(
            error.contains("LLM_GIGA_URL") && error.contains("LLM_GIGA_MODEL"),
            "old architect variables must not satisfy {mode}: {error}"
        );
        assert!(
            !error.contains("LLM_ARCHITECT_"),
            "the diagnostic still names an old variable: {error}"
        );
    }

    let mid_legacy_key = start_with_smoll(&[
        ("AGENT_MODE", "mid"),
        ("LLM_MID_URL", MID_HTTPS),
        ("LLM_API_KEY", "legacy-key"),
        ("LLM_AUTH", "none"),
        ("LLM_ARCHITECT_API_KEY", "legacy-key"),
        ("LLM_ARCHITECT_AUTH", "none"),
    ]);
    let error = assert_one_error(&mid_legacy_key);
    assert!(
        error.contains("remote mid endpoint"),
        "the mid https endpoint must still demand a canonical key: {error}"
    );
    assert!(
        mid_legacy_key.stderr.contains("LLM_MID_API_KEY"),
        "a legacy key must not satisfy the mid endpoint:\n{}",
        mid_legacy_key.stderr
    );

    let giga_legacy_key = start_with_smoll(&[
        ("AGENT_MODE", "giga"),
        ("LLM_GIGA_URL", GIGA_HTTPS),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
        ("LLM_API_KEY", "legacy-key"),
        ("LLM_AUTH", "none"),
        ("LLM_ARCHITECT_API_KEY", "legacy-key"),
        ("LLM_ARCHITECT_AUTH", "none"),
    ]);
    let error = assert_one_error(&giga_legacy_key);
    assert!(
        error.contains("remote giga endpoint"),
        "the giga https endpoint must still demand a canonical key: {error}"
    );
    assert!(
        giga_legacy_key.stderr.contains("LLM_GIGA_API_KEY"),
        "a legacy key must not satisfy the giga endpoint:\n{}",
        giga_legacy_key.stderr
    );
}

/// Regression: keyless HTTP endpoints remain accepted in every mode.
#[test]
fn when_starting_given_http_keyless_provider_then_preserves_existing_acceptance() {
    let mid = start_with_smoll(&[
        ("AGENT_MODE", "mid"),
        ("LLM_MID_URL", MID_URL),
        ("LLM_MID_MODEL", MID_MODEL),
    ]);
    mid.assert_success();
    mid.assert_reports(&mid_description());

    let giga = start_with_smoll(&[
        ("AGENT_MODE", "giga"),
        ("LLM_GIGA_URL", GIGA_URL),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]);
    giga.assert_success();
    giga.assert_reports(&giga_description());

    let hybrid = start_with_smoll(&[
        ("AGENT_MODE", "hybrid"),
        ("LLM_MID_URL", MID_URL),
        ("LLM_MID_MODEL", MID_MODEL),
        ("LLM_GIGA_URL", GIGA_URL),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]);
    hybrid.assert_success();
    hybrid.assert_reports(&hybrid_description());
}

/// Empty/zero/nil boundary: unset, empty and whitespace-only modes are blank,
/// not unknown modes, and resolve to the mid mode's local defaults.
#[test]
fn when_starting_given_unset_or_blank_mode_then_defaults_to_mid() {
    let unset = start_with_smoll(&[]);
    unset.assert_success();
    unset.assert_reports(
        "mode mid: plan/spec/tickets/triage/code/review -> chat-completions (local-model), summary -> anthropic-messages (smoll-model)",
    );

    for raw in ["", "   ", "\t \n"] {
        let run = start_with_smoll(&[("AGENT_MODE", raw)]);
        run.assert_success();
        assert!(
            run.stdout.contains("mode mid:"),
            "blank AGENT_MODE={raw:?} must resolve to mid\nstdout:\n{}",
            run.stdout
        );
        assert!(
            run.stdout.contains("chat-completions (local-model)"),
            "blank AGENT_MODE={raw:?} must keep the mid defaults\nstdout:\n{}",
            run.stdout
        );
    }
}

/// Blank canonical optional values behave as unset, so the local defaults and
/// keyless local use survive even when the variables are present.
#[test]
fn when_starting_given_blank_optional_values_then_uses_local_defaults() {
    let run = start_with_smoll(&[
        ("AGENT_MODE", "mid"),
        ("LLM_MID_URL", "   "),
        ("LLM_MID_MODEL", "\t "),
        ("LLM_MID_API_KEY", "   "),
        ("LLM_MID_AUTH", "   "),
        ("LLM_MID_REASONING_EFFORT", "   "),
        ("LLM_GIGA_URL", "\t"),
        ("LLM_GIGA_MODEL", "   "),
    ]);

    run.assert_success();
    run.assert_reports(
        "mode mid: plan/spec/tickets/triage/code/review -> chat-completions (local-model), summary -> anthropic-messages (smoll-model)",
    );
}

/// Minimum valid boundary: the two giga coordinates alone are enough to start,
/// in giga and in hybrid mode, with no key or auth override.
#[test]
fn when_starting_given_only_required_giga_coordinates_then_succeeds() {
    for mode in ["giga", "hybrid"] {
        let run = start_with_smoll(&[
            ("AGENT_MODE", mode),
            ("LLM_GIGA_URL", GIGA_URL),
            ("LLM_GIGA_MODEL", GIGA_MODEL),
        ]);
        run.assert_success();
        assert!(
            run.stdout.contains(&format!("mode {mode}:")),
            "minimal {mode} startup must report its mode\nstdout:\n{}",
            run.stdout
        );
    }
}

/// Upper boundary: a complete canonical environment block resolves in every
/// mode, and the resolved routing names the models that were supplied.
#[test]
fn when_starting_given_every_canonical_variable_then_resolves_all_settings() {
    let mid = start_with_smoll(&full_environment("mid"));
    mid.assert_success();
    mid.assert_reports(&mid_description());

    let giga = start_with_smoll(&full_environment("giga"));
    giga.assert_success();
    giga.assert_reports(&giga_description());

    let hybrid = start_with_smoll(&full_environment("hybrid"));
    hybrid.assert_success();
    hybrid.assert_reports(&hybrid_description());
}

/// Malformed/invalid payload: a giga block carrying exactly one coordinate is
/// fatal in every mode and names the canonical variable that is missing.
#[test]
fn when_starting_given_half_written_giga_coordinates_then_names_missing_variable() {
    for mode in ["mid", "giga", "hybrid"] {
        let url_only = start_with_smoll(&[("AGENT_MODE", mode), ("LLM_GIGA_URL", GIGA_URL)]);
        let error = assert_one_error(&url_only);
        assert_eq!(
            error,
            "[ERROR] The giga provider is half-configured: LLM_GIGA_MODEL is not set. Set it, or unset the other one.",
            "wrong diagnostic for {mode} with only LLM_GIGA_URL"
        );
        assert!(
            !error.contains("LLM_ARCHITECT_"),
            "the diagnostic names an old variable: {error}"
        );

        let model_only = start_with_smoll(&[("AGENT_MODE", mode), ("LLM_GIGA_MODEL", GIGA_MODEL)]);
        let error = assert_one_error(&model_only);
        assert_eq!(
            error,
            "[ERROR] The giga provider is half-configured: LLM_GIGA_URL is not set. Set it, or unset the other one.",
            "wrong diagnostic for {mode} with only LLM_GIGA_MODEL"
        );
        assert!(
            !error.contains("LLM_ARCHITECT_"),
            "the diagnostic names an old variable: {error}"
        );
    }
}

/// Malformed/invalid payload: giga and hybrid modes with no giga block name
/// both required canonical coordinates.
#[test]
fn when_starting_given_absent_giga_coordinates_then_requires_both_canonical_variables() {
    for mode in ["giga", "hybrid"] {
        let run = start_with_smoll(&[("AGENT_MODE", mode)]);
        let error = assert_one_error(&run);

        assert!(
            error.contains("LLM_GIGA_URL"),
            "LLM_GIGA_URL missing from the {mode} diagnostic: {error}"
        );
        assert!(
            error.contains("LLM_GIGA_MODEL"),
            "LLM_GIGA_MODEL missing from the {mode} diagnostic: {error}"
        );
        assert!(
            !error.contains("LLM_ARCHITECT_") && !error.contains("LLM_PROVIDER_"),
            "the diagnostic still names an old variable: {error}"
        );
    }
}

/// Unauthorized/forbidden boundary: a keyless https provider fails with the
/// actual canonical role and that role's own variables, while a key or
/// `AUTH=none` lets the same endpoint start.
#[test]
fn when_starting_given_keyless_https_mid_or_giga_then_reports_role_specific_hint() {
    let mid = start_with_smoll(&[("AGENT_MODE", "mid"), ("LLM_MID_URL", MID_HTTPS)]);
    let error = assert_one_error(&mid);
    assert!(error.contains("remote mid endpoint"), "wrong role: {error}");
    assert!(error.contains(MID_HTTPS), "wrong endpoint: {error}");
    assert!(
        mid.stderr
            .contains("Set LLM_MID_API_KEY, or set LLM_MID_AUTH=none for a keyless endpoint."),
        "missing mid key/auth hint:\n{}",
        mid.stderr
    );
    assert!(
        !mid.stderr.contains("LLM_GIGA_") && !mid.stderr.contains("LLM_ARCHITECT_"),
        "a mid error must not mention another role's variables:\n{}",
        mid.stderr
    );

    let giga = start_with_smoll(&[
        ("AGENT_MODE", "giga"),
        ("LLM_GIGA_URL", GIGA_HTTPS),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]);
    let error = assert_one_error(&giga);
    assert!(
        error.contains("remote giga endpoint"),
        "wrong role: {error}"
    );
    assert!(error.contains(GIGA_HTTPS), "wrong endpoint: {error}");
    assert!(
        giga.stderr
            .contains("Set LLM_GIGA_API_KEY, or set LLM_GIGA_AUTH=none for a keyless endpoint."),
        "missing giga key/auth hint:\n{}",
        giga.stderr
    );
    assert!(
        !giga.stderr.contains("LLM_MID_") && !giga.stderr.contains("LLM_ARCHITECT_"),
        "a giga error must not mention another role's variables:\n{}",
        giga.stderr
    );

    let hybrid_mid_keyless = start_with_smoll(&[
        ("AGENT_MODE", "hybrid"),
        ("LLM_MID_URL", MID_HTTPS),
        ("LLM_GIGA_URL", GIGA_URL),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]);
    let error = assert_one_error(&hybrid_mid_keyless);
    assert!(
        error.contains("remote mid endpoint"),
        "hybrid mode validates the mid block first: {error}"
    );

    let hybrid_giga_keyless = start_with_smoll(&[
        ("AGENT_MODE", "hybrid"),
        ("LLM_MID_URL", MID_HTTPS),
        ("LLM_MID_API_KEY", "sk-mid"),
        ("LLM_GIGA_URL", GIGA_HTTPS),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]);
    let error = assert_one_error(&hybrid_giga_keyless);
    assert!(
        error.contains("remote giga endpoint"),
        "hybrid mode validates the giga block too: {error}"
    );

    let keyed_mid = start_with_smoll(&[
        ("AGENT_MODE", "mid"),
        ("LLM_MID_URL", MID_HTTPS),
        ("LLM_MID_API_KEY", "sk-test"),
    ]);
    keyed_mid.assert_success();

    let keyed_giga = start_with_smoll(&[
        ("AGENT_MODE", "giga"),
        ("LLM_GIGA_URL", GIGA_HTTPS),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
        ("LLM_GIGA_API_KEY", "sk-test"),
    ]);
    keyed_giga.assert_success();

    let keyless_but_disabled_mid = start_with_smoll(&[
        ("AGENT_MODE", "mid"),
        ("LLM_MID_URL", MID_HTTPS),
        ("LLM_MID_AUTH", " NONE "),
    ]);
    keyless_but_disabled_mid.assert_success();

    let keyless_but_disabled_giga = start_with_smoll(&[
        ("AGENT_MODE", "giga"),
        ("LLM_GIGA_URL", GIGA_HTTPS),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
        ("LLM_GIGA_AUTH", " NONE "),
    ]);
    keyless_but_disabled_giga.assert_success();
}

/// Edge-case table: in every mode, a missing, empty or whitespace-only Smoll
/// model or key fails startup with exit 1 and one [ERROR] line that names the
/// missing canonical variable and its configuration guidance.
#[test]
fn when_resolving_given_missing_empty_or_whitespace_smoll_coordinates_then_names_the_missing_variable()
 {
    for mode in ["mid", "giga", "hybrid"] {
        for missing in ["LLM_SMOLL_MODEL", "LLM_SMOLL_API_KEY"] {
            for blank in [None, Some(""), Some("   "), Some("\t \n")] {
                let mut envs = mode_requirements(mode);
                if missing == "LLM_SMOLL_MODEL" {
                    envs.push(("LLM_SMOLL_API_KEY", "sk-smoll"));
                } else {
                    envs.push(("LLM_SMOLL_MODEL", SMOLL_MODEL));
                }
                if let Some(value) = blank {
                    envs.push((missing, value));
                }

                let run = start(&envs);
                let error = assert_one_error(&run);
                assert!(error.contains(missing), "mode {mode}: {error}");
                assert!(error.contains("LLM_SMOLL_MODEL"), "mode {mode}: {error}");
                assert!(error.contains("LLM_SMOLL_API_KEY"), "mode {mode}: {error}");
                assert!(error.contains("Set"), "mode {mode}: {error}");
            }
        }
    }
}

/// Malformed/invalid payload: a blank Smoll model or key is fatal, with status
/// 1, exactly one [ERROR] line, the canonical variable and configuration
/// guidance.
#[test]
fn when_starting_given_blank_smoll_model_or_key_then_exits_with_one_guided_error() {
    for mode in ["mid", "giga", "hybrid"] {
        for (missing, other) in [
            ("LLM_SMOLL_MODEL", ("LLM_SMOLL_API_KEY", "sk-smoll")),
            ("LLM_SMOLL_API_KEY", ("LLM_SMOLL_MODEL", SMOLL_MODEL)),
        ] {
            for blank in ["", "   ", "\t \n"] {
                let mut envs = mode_requirements(mode);
                envs.push(other);
                envs.push((missing, blank));

                let run = start(&envs);
                let error = assert_one_error(&run);
                assert!(error.contains(missing), "mode {mode}: {error}");
                assert!(
                    error.contains("LLM_SMOLL_MODEL") && error.contains("LLM_SMOLL_API_KEY"),
                    "mode {mode}: {error}"
                );
                assert!(error.contains("Set"), "mode {mode}: {error}");
            }
        }
    }
}

/// Minimum valid boundary: the required Smoll coordinates plus each mode's
/// existing provider requirements start the binary, with the default Messages
/// endpoint when no URL is supplied and a supplied override when there is one.
#[test]
fn when_starting_given_smoll_coordinates_and_mode_requirements_then_starts_with_the_default_endpoint()
 {
    assert_eq!(
        SMOLL_DEFAULT_URL, "https://api.anthropic.com/v1/messages",
        "the documented Messages endpoint"
    );

    for mode in ["mid", "giga", "hybrid"] {
        let mut default_envs = mode_requirements(mode);
        default_envs.extend(smoll_environment());
        let default = start(&default_envs);
        default.assert_success();
        default.assert_reports(&format!("summary -> anthropic-messages ({SMOLL_MODEL})"));

        for blank in ["", "   ", "\t \n"] {
            let mut envs = mode_requirements(mode);
            envs.extend(smoll_environment());
            envs.push(("LLM_SMOLL_URL", blank));
            let blank_url = start(&envs);
            blank_url.assert_success();
            blank_url.assert_reports(&format!("summary -> anthropic-messages ({SMOLL_MODEL})"));
        }

        let mut override_envs = mode_requirements(mode);
        override_envs.extend(smoll_environment());
        override_envs.push(("LLM_SMOLL_URL", SMOLL_URL));
        let overridden = start(&override_envs);
        overridden.assert_success();
        overridden.assert_reports(&format!("summary -> anthropic-messages ({SMOLL_MODEL})"));
    }
}

/// Unauthorized/forbidden boundary: every Mid and Giga credential, the old
/// generic and architect variables, and every auth switch cannot satisfy a
/// missing Smoll model or key. Startup refuses the fallback instead of routing
/// Summary elsewhere.
#[test]
fn when_configuring_given_other_provider_credentials_without_smoll_credentials_then_refuses_provider_fallback()
 {
    for mode in ["mid", "giga", "hybrid"] {
        let mut envs = full_environment(mode);
        envs.extend([
            (
                "LLM_PROVIDER_URL",
                "https://legacy.test/v1/chat/completions",
            ),
            ("LLM_MODEL", "legacy-model"),
            ("LLM_API_KEY", "legacy-key"),
            ("LLM_AUTH", "none"),
            ("LLM_ARCHITECT_URL", "https://legacy.test/v1/responses"),
            ("LLM_ARCHITECT_MODEL", "legacy-giga-model"),
            ("LLM_ARCHITECT_API_KEY", "legacy-key"),
            ("LLM_ARCHITECT_AUTH", "none"),
        ]);

        let run = start(&envs);
        let error = assert_one_error(&run);
        assert!(
            error.contains("LLM_SMOLL_MODEL") || error.contains("LLM_SMOLL_API_KEY"),
            "mode {mode}: {error}"
        );
        assert!(!error.contains(MID_MODEL), "mode {mode}: {error}");
        assert!(!error.contains(GIGA_MODEL), "mode {mode}: {error}");
    }
}

/// Write one malformed session metrics document under a corpus directory, so
/// the corpus report can show which directory was scanned without needing a
/// provider or a valid run-metrics payload.
fn malformed_session(corpus: &Path, session: &str) {
    let directory = corpus.join(session);
    fs::create_dir_all(&directory).expect("the session directory is created");
    fs::write(directory.join("metrics.json"), "not a run-metrics document")
        .expect("the malformed metrics document is written");
}

/// Core entry-point behavior: a metrics request needs no provider credentials
/// and never loads `.env` or reaches provider startup. The default request
/// scans `<project_root>/.ejaj`, while an explicit relative directory is used
/// exactly as given from the process working directory.
#[test]
fn when_metrics_are_requested_given_missing_credentials_then_prints_the_report() {
    let scratch = Scratch::new();
    malformed_session(&scratch.path().join(".ejaj"), "session-a");
    fs::write(
        scratch.path().join(".env"),
        "AGENT_MODE=mystery\nAGENT_MODE=also-a-mystery\n",
    )
    .expect("the dotenv fixture is written");

    let default = start_in(&scratch, &[], &["--metrics"]);
    default.assert_success();
    assert!(
        default.stdout.starts_with(
            "0 runs analyzed, 1 metrics files skipped\n\n# ejaj Execution Metrics\n\n"
        ),
        "the report must appear verbatim off-terminal with no prefix or startup noise\nstdout:\n{}",
        default.stdout
    );
    assert!(
        default.stdout.ends_with("- Loop elapsed: 0 ms\n") && !default.stdout.ends_with("\n\n"),
        "the report must end with exactly one final newline\nstdout:\n{}",
        default.stdout
    );
    assert!(
        default.stdout.contains("# ejaj Execution Metrics"),
        "the default metrics request must print the report\nstdout:\n{}",
        default.stdout
    );
    assert!(
        default
            .stdout
            .contains("0 runs analyzed, 1 metrics files skipped"),
        "the default request must scan <project_root>/.ejaj\nstdout:\n{}",
        default.stdout
    );
    assert!(
        !default.stdout.contains("[INFO]") && !default.stdout.contains("mode mid:"),
        "a metrics request must not describe provider configuration\nstdout:\n{}",
        default.stdout
    );
    assert_eq!(
        default.stderr, "",
        "a metrics request must not load .env or report startup diagnostics"
    );

    let explicit_corpus = scratch.path().join("relative-corpus");
    malformed_session(&explicit_corpus, "session-b");
    malformed_session(&explicit_corpus, "session-c");

    let explicit = start_in(&scratch, &[], &["--metrics", "relative-corpus"]);
    explicit.assert_success();
    assert!(
        explicit.stdout.starts_with(
            "0 runs analyzed, 2 metrics files skipped\n\n# ejaj Execution Metrics\n\n"
        ),
        "the explicit report must appear verbatim off-terminal with no prefix or startup noise\nstdout:\n{}",
        explicit.stdout
    );
    assert!(
        explicit.stdout.ends_with("- Loop elapsed: 0 ms\n") && !explicit.stdout.ends_with("\n\n"),
        "the explicit report must end with exactly one final newline\nstdout:\n{}",
        explicit.stdout
    );
    assert!(
        explicit.stdout.contains("# ejaj Execution Metrics"),
        "the explicit metrics request must print the report\nstdout:\n{}",
        explicit.stdout
    );
    assert!(
        explicit
            .stdout
            .contains("0 runs analyzed, 2 metrics files skipped"),
        "the explicit relative directory must be scanned from the working directory\nstdout:\n{}",
        explicit.stdout
    );
    assert!(
        !explicit.stdout.contains("[INFO]") && !explicit.stdout.contains("mode mid:"),
        "an explicit metrics request must not describe provider configuration\nstdout:\n{}",
        explicit.stdout
    );
    assert_eq!(
        explicit.stderr, "",
        "an explicit metrics request must not load .env or report startup diagnostics"
    );
}

/// Core entry-point behavior / malformed input: every unsupported argument
/// form prints exactly one usage diagnostic to stderr, prints no report and
/// exits with status 1.
#[test]
fn when_running_given_unsupported_arguments_then_prints_new_usage_line_and_exits() {
    let cases: &[&[&str]] = &[
        &["prompt.md"],
        &["--unknown"],
        &["one", "two"],
        &["--metrics", "--verbose"],
        &["--metrics", "-"],
        &["--metrics", "corpus", "extra"],
        &["--dirty"],
        &["--dirty="],
        &["--dirty=bogus"],
        &["--dirty=Stash"],
        &["--dirty=stash", "--metrics"],
        &["--metrics", "--dirty=stash"],
        &["--dirty=stash", "--diagnose"],
        &["--diagnose", "--dirty=stash"],
    ];

    for &args in cases {
        let run = start_with_args(&[], args);
        let error = assert_one_error(&run);
        assert_eq!(
            error,
            "[ERROR] Usage: ejaj [--dirty=stash|continue|abort] [--metrics [ejaj-dir]] [--diagnose [path]]",
            "wrong usage diagnostic for {args:?}"
        );
        assert!(
            !run.stdout.contains("# ejaj Execution Metrics"),
            "{args:?} must not print a metrics report\nstdout:\n{}",
            run.stdout
        );
        assert!(
            !run.stdout.contains("mode mid:") && !run.stdout.contains("[INFO]"),
            "{args:?} must not reach provider startup\nstdout:\n{}",
            run.stdout
        );
    }
}

/// Core entry-point behavior: an explicit diagnostic target that does not
/// exist fails with one [ERROR] line naming the path exactly as supplied,
/// before any dotenv load or provider configuration can run.
#[test]
fn when_running_diagnose_given_missing_explicit_path_then_exits_one_error_before_configuration() {
    let scratch = Scratch::new();
    duplicate_dotenv_key(&scratch);

    let run = start_in(&scratch, &[], &["--diagnose", "missing-corpus"]);
    let error = assert_one_error(&run);

    assert!(
        error.starts_with("[ERROR] Could not diagnose the target at missing-corpus: "),
        "the diagnostic must name the supplied target: {error}"
    );
    assert_eq!(
        run.stdout, "",
        "a failed diagnostic target must print no configuration description"
    );
    assert_eq!(
        run.stderr.lines().count(),
        1,
        "validation must run before the .env load: {}",
        run.stderr
    );
}

/// Edge-case table: a regular file is not a diagnostic directory, so it fails
/// with the same single-line shape and status 1, again before configuration.
#[test]
fn when_running_diagnose_given_regular_file_explicit_path_then_exits_one_error_before_configuration()
 {
    let scratch = Scratch::new();
    duplicate_dotenv_key(&scratch);
    fs::write(scratch.path().join("target.md"), "not a directory")
        .expect("the regular file is written");

    let run = start_in(&scratch, &[], &["--diagnose", "target.md"]);
    let error = assert_one_error(&run);

    assert!(
        error.starts_with("[ERROR] Could not diagnose the target at target.md: "),
        "the diagnostic must name the supplied regular file: {error}"
    );
    assert_eq!(
        run.stdout, "",
        "a failed diagnostic target must print no configuration description"
    );
    assert_eq!(
        run.stderr.lines().count(),
        1,
        "validation must run before the .env load: {}",
        run.stderr
    );
}

/// Core entry-point behavior: a relative explicit target is resolved against
/// the process working directory and an absolute one is used as supplied, so
/// both pass target validation and reach provider configuration afterwards.
#[test]
fn when_running_diagnose_given_relative_or_absolute_directory_then_reaches_configuration() {
    let scratch = Scratch::new();
    fs::create_dir(scratch.path().join("corpus")).expect("the corpus directory is created");

    let relative = start_in(&scratch, &[], &["--diagnose", "corpus"]);
    let error = assert_one_error(&relative);
    assert!(
        error.contains("LLM_SMOLL_MODEL") || error.contains("LLM_SMOLL_API_KEY"),
        "a relative directory under the working directory must pass validation and reach configuration: {error}"
    );
    assert!(
        !error.contains("Could not diagnose the target"),
        "a relative directory under the working directory must pass target validation: {error}"
    );

    let absolute_path = scratch.path().join("corpus");
    let absolute_text = absolute_path
        .to_str()
        .expect("the scratch path is valid UTF-8");
    let absolute = start_in(&scratch, &[], &["--diagnose", absolute_text]);
    let error = assert_one_error(&absolute);
    assert!(
        error.contains("LLM_SMOLL_MODEL") || error.contains("LLM_SMOLL_API_KEY"),
        "an absolute directory must pass validation and reach configuration: {error}"
    );
    assert!(
        !error.contains("Could not diagnose the target"),
        "an absolute directory must pass target validation: {error}"
    );
}

/// Core entry-point behavior: with otherwise valid provider configuration, a
/// root that is not a Git repository passes configuration and root entry, then
/// fails at session opening with exactly one Git preflight [ERROR] line and
/// status 1.
#[test]
fn when_running_diagnose_given_non_repository_root_then_exits_one_git_preflight_error() {
    let scratch = Scratch::new();
    let run = start_in(
        &scratch,
        &with_smoll(&[("AGENT_MODE", "mid")]),
        &["--diagnose"],
    );
    let error = assert_one_error(&run);

    assert!(
        error.starts_with("[ERROR] Cannot start the diagnose session: Git preflight failed: "),
        "the one fatal line must be the Git preflight failure: {error}"
    );
    assert!(
        run.stdout.contains("[INFO] mode mid:"),
        "configuration must be reported before the session opens\nstdout:\n{}",
        run.stdout
    );
}

/// Contract: a corpus scan failure is one [ERROR] diagnostic on stderr and a
/// status of 1, never a report on stdout.
#[test]
fn when_metrics_are_requested_given_unreadable_corpus_then_prints_one_scan_error() {
    let scratch = Scratch::new();
    fs::write(
        scratch.path().join("blocked"),
        "this is a file, not a directory",
    )
    .expect("the blocking file is written");

    let run = start_in(&scratch, &[], &["--metrics", "blocked/corpus"]);
    let error = assert_one_error(&run);
    assert!(
        error.starts_with("[ERROR] Could not read the metrics corpus at blocked/corpus: "),
        "the scan error must name the requested corpus: {error}"
    );
    assert!(
        !run.stdout.contains("# ejaj Execution Metrics"),
        "a failed scan must not print a report\nstdout:\n{}",
        run.stdout
    );
}

/// Regression: with no arguments the ordinary interactive startup is retained,
/// so missing provider credentials still reach configuration and fail there
/// rather than being mistaken for a metrics request.
#[test]
fn when_no_arguments_are_supplied_given_missing_provider_credentials_then_preserves_interactive_startup_behavior()
 {
    let run = start(&[]);
    let error = assert_one_error(&run);
    assert!(
        error.contains("LLM_SMOLL_MODEL") || error.contains("LLM_SMOLL_API_KEY"),
        "no-argument startup must still require provider configuration: {error}"
    );
    assert!(
        !error.contains("Usage:"),
        "no arguments must not be reported as a usage error: {error}"
    );
    assert!(
        !run.stdout.contains("# ejaj Execution Metrics"),
        "no-argument startup must not print a metrics report\nstdout:\n{}",
        run.stdout
    );
}
// -- Optional Jeff startup validation

/// The mode's own mid and giga coordinates, so every Jeff case exercises Jeff's
/// startup rule rather than a mode requirement.
fn mode_provider_environment(mode: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("AGENT_MODE", mode),
        ("LLM_MID_URL", MID_URL),
        ("LLM_MID_MODEL", MID_MODEL),
        ("LLM_GIGA_URL", GIGA_URL),
        ("LLM_GIGA_MODEL", GIGA_MODEL),
    ]
}

/// The same coordinates plus one complete remote Jeff block with no key.
fn remote_jeff_environment(mode: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut envs = mode_provider_environment(mode);
    envs.push(("LLM_JEFF_URL", JEFF_HTTPS));
    envs.push(("LLM_JEFF_MODEL", JEFF_MODEL));
    envs
}

/// The startup description each mode prints for
/// [`mode_provider_environment`].
fn mode_description(mode: &'static str) -> String {
    match mode {
        "giga" => giga_description(),
        "hybrid" => hybrid_description(),
        _ => mid_description(),
    }
}

/// Core entry-point behavior, unauthorized/forbidden boundary: in every mode a
/// remote Jeff endpoint with no key and auth still enabled is fatal -- one
/// [ERROR] line naming the jeff role and the Jeff endpoint, Jeff's own hint,
/// and exit status 1 -- regardless of the mode-selected providers present.
#[test]
fn when_starting_given_remote_jeff_without_key_or_auth_disable_then_prints_single_fatal_error_and_exits_1()
 {
    for mode in ["mid", "giga", "hybrid"] {
        let run = start_with_smoll(&remote_jeff_environment(mode));
        let error = assert_one_error(&run);

        assert_eq!(
            error,
            format!("[ERROR] No API key configured for the remote jeff endpoint {JEFF_HTTPS}.")
                .as_str(),
            "{mode} startup must name the jeff role and the Jeff endpoint"
        );
        assert!(
            run.stderr.contains(
                "Set LLM_JEFF_API_KEY, or set LLM_JEFF_AUTH=none for a keyless endpoint."
            ),
            "{mode} startup must print the Jeff hint\nstderr:\n{}",
            run.stderr
        );
        assert!(
            !run.stderr.contains("LLM_MID_API_KEY") && !run.stderr.contains("LLM_GIGA_API_KEY"),
            "a Jeff error must print only Jeff's own variables\nstderr:\n{}",
            run.stderr
        );
    }
}
/// Core entry-point behavior: the same remote Jeff endpoint starts in every
/// mode when auth is explicitly disabled with no key, and when a non-blank key
/// is supplied -- and the usual startup description is still printed.
#[test]
fn when_starting_given_remote_jeff_with_auth_none_or_with_key_then_startup_validation_accepts() {
    for mode in ["mid", "giga", "hybrid"] {
        let mut keyless = remote_jeff_environment(mode);
        keyless.push(("LLM_JEFF_AUTH", "none"));
        let disabled = start_with_smoll(&keyless);
        disabled.assert_success();
        disabled.assert_reports(&mode_description(mode));

        let mut keyed = remote_jeff_environment(mode);
        keyed.push(("LLM_JEFF_API_KEY", "sk-jeff"));
        let authenticated = start_with_smoll(&keyed);
        authenticated.assert_success();
        authenticated.assert_reports(&mode_description(mode));
    }
}

/// Regression: with no Jeff coordinates at all, startup keeps the pre-change
/// outcome in every mode -- success, and the same routing description -- so the
/// added Jeff rule never changes an existing configuration.
#[test]
fn when_starting_given_jeff_absent_then_startup_matches_pre_change_outcome() {
    for mode in ["mid", "giga", "hybrid"] {
        let run = start_with_smoll(&mode_provider_environment(mode));
        assert!(
            run.error_lines().is_empty(),
            "{mode} startup without Jeff must print no [ERROR] line\nstderr:\n{}",
            run.stderr
        );
        run.assert_success();
        run.assert_reports(&mode_description(mode));
    }
}
