use ejaj::Config;
use ejaj::loops::diagnose::{Outcome, Session};
use ejaj::metrics::DiagnoseTarget;
use ejaj::pipeline::{DirtyPolicy, Pipeline, Step};
use ejaj::status;
use rustyline::error::ReadlineError;
use rustyline::{Cmd, DefaultEditor, EventHandler, KeyCode, KeyEvent, Modifiers};
use std::cell::RefCell;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};
use std::time::{SystemTime, UNIX_EPOCH};

/// Load `.env` into the process environment, keeping dotenvy's rule that an
/// already-set variable is never overwritten, but reporting keys that `.env`
/// defines more than once. With two provider blocks the first definition wins,
/// which otherwise looks like the agent ignoring the provider you configured.
fn load_dotenv() {
    let Some(iter) = dotenv_pairs() else {
        return;
    };

    let mut seen: Vec<String> = Vec::new();
    for item in iter {
        if !load_dotenv_item(item, &mut seen) {
            return;
        }
    }
}

/// The iterator over .env pairs, or none after the load failure is reported.
/// Keeping the fallible open here leaves the loading loop itself branch-light.
fn dotenv_pairs() -> Option<impl Iterator<Item = Result<(String, String), dotenvy::Error>>> {
    match dotenvy::from_filename_iter(".env") {
        Ok(iter) => Some(iter),
        Err(e) => {
            log_dotenv_debug("Could not load .env file", &e);
            None
        }
    }
}

/// Report one .env loading diagnostic without letting a failed log write
/// disturb startup.
fn log_dotenv_debug(context: &str, error: &dyn std::fmt::Display) {
    let _ = status::shared().stderr_log(&format!("[DEBUG] {}: {}", context, error));
}

/// Apply one parsed .env pair. A parse failure is reported and stops the load,
/// exactly as a failed load does. A duplicate key keeps the first value and
/// reports the existing warning. Returns false when loading must stop.
fn load_dotenv_item(
    item: Result<(String, String), dotenvy::Error>,
    seen: &mut Vec<String>,
) -> bool {
    let Some(pair) = parsed_dotenv_pair(item) else {
        return false;
    };
    let (pair, warning) = track_dotenv_pair(pair, seen);
    if let Some(warning) = warning {
        let _ = status::shared().stderr_log(&warning);
    }
    apply_dotenv_pair(pair);
    true
}

/// A parsed pair, or none after the parse failure is reported.
fn parsed_dotenv_pair(item: Result<(String, String), dotenvy::Error>) -> Option<(String, String)> {
    match item {
        Ok(pair) => Some(pair),
        Err(e) => {
            log_dotenv_debug("Could not parse .env file", &e);
            None
        }
    }
}

/// Write one pair into the process environment unless the variable is already
/// set, which is dotenvy's established precedence.
fn apply_dotenv_pair((key, value): (String, String)) {
    if env::var_os(&key).is_none() {
        // Safe: single-threaded, before any other thread is spawned.
        unsafe { env::set_var(&key, value) };
    }
}

/// Record one successfully parsed `.env` pair in `seen`, returning the pair
/// unchanged for environment application plus the existing duplicate warning
/// when this key was already defined. The first definition wins because the
/// caller only writes a key the process environment does not already hold, so a
/// later definition is reported but not applied.
fn track_dotenv_pair(
    pair: (String, String),
    seen: &mut Vec<String>,
) -> ((String, String), Option<String>) {
    let key = pair.0.clone();
    let warning = if seen.contains(&key) {
        Some(format!(
            "[WARN] .env sets {} more than once; the first value wins and later ones are \
             ignored. Comment out the provider block you are not using.",
            key
        ))
    } else {
        None
    };
    seen.push(key);
    (pair, warning)
}

/// A directory name for one handoff. Prefers `date +%Y%m%d-%H%M%S` (local time,
/// human-readable and lexically sortable) through the same `Command` pattern
/// [`project_root`] uses, so no new dependency is needed. If `date` is missing,
/// fails, or returns nothing, fall back to seconds since the Unix epoch so a
/// directory can always be named.
fn plan_timestamp() -> String {
    let from_date = Command::new("date")
        .arg("+%Y%m%d-%H%M%S")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|stamp| !stamp.is_empty());
    if let Some(stamp) = from_date {
        return stamp;
    }

    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since_epoch) => since_epoch.as_secs().to_string(),
        Err(_) => "0".to_string(),
    }
}

/// The directory for one handoff, `.ejaj/<timestamp>/`. All artifacts of that
/// handoff -- `plan.md`, `spec.md`, `ticket-triage.md`, the end-of-run
/// `queue-report.md`, `review.md` and `change-summary.md`, and the per-ticket
/// files under `tickets/` -- land here, so a single directory holds the whole
/// exchange.
fn handoff_dir() -> PathBuf {
    Path::new(".ejaj").join(plan_timestamp())
}

/// Resolve the one directory the agent is allowed to work in: the git top
/// level that owns the current working directory, falling back to the cwd when
/// not inside a repo. Handing this to the model removes the guesswork that made
/// it wander the disk in the first place.
fn project_root() -> String {
    Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|path| !path.is_empty())
        .or_else(|| {
            env::current_dir()
                .ok()
                .map(|path| path.display().to_string())
        })
        .unwrap_or_else(|| ".".to_string())
}

/// Appended to every system prompt: the concrete project root plus the rule
/// that everything the agent reads or searches must live under it. The process
/// working directory is pinned to the root in [`main`], so the model is told to
/// take that for granted and use paths relative to the project root without a
/// `cd <root> &&` prefix.
fn scope_notice(root: &str) -> String {
    format!(
        "\n\nThe project root is `{root}`. Work only inside it: never read, list, or \
         search outside this directory (`/`, `~`, `/etc`, sibling projects), and never \
         inspect `target/` or `.git/`. The working directory is already set to the project \
         root, so always use paths relative to `{root}` and never prefix a command with \
         `cd {root} &&`.\n"
    )
}

/// The REPL's Enter bindings, in one definition so `main` registers exactly
/// this mapping and no second, contradictory one can appear: plain Enter
/// submits the prompt, Alt+Enter inserts a soft newline.
fn repl_keybindings() -> [(KeyEvent, Cmd); 2] {
    [
        (KeyEvent(KeyCode::Enter, Modifiers::NONE), Cmd::AcceptLine),
        (KeyEvent(KeyCode::Enter, Modifiers::ALT), Cmd::Newline),
    ]
}

/// Build the validated configuration and report what it resolved to, in the
/// order the process has always used.
fn configured() -> Config {
    let config = Config::from_env();
    config.validate();
    let _ = status::shared().stdout_log(&format!("[INFO] {}", config.describe()));
    config
}

/// Resolve the one project root and make it the process working directory.
/// A root that no longer exists is fatal: running commands against the wrong
/// directory is worse than stopping. The diagnostic and exit are unchanged.
fn enter_project_root() -> String {
    let root = project_root();
    if let Err(e) = env::set_current_dir(&root) {
        let _ = status::shared().stderr_log(&format!(
            "[ERROR] Could not set the working directory to the project root {}: {}",
            root, e
        ));
        exit(1);
    }
    root
}

/// The real line editor: arrow keys move the cursor, Up/Down walk the history,
/// Ctrl-C abandons the current line and Ctrl-D exits. Without it, raw ANSI
/// escape sequences (e.g. ^[[C) would be inserted as literal text. A failed
/// initialization keeps its existing fatal diagnostic and exit status.
fn line_editor() -> DefaultEditor {
    match DefaultEditor::new() {
        Ok(rl) => rl,
        Err(e) => {
            let _ = status::shared().stderr_log(&format!(
                "[ERROR] Could not initialize the line editor: {}",
                e
            ));
            exit(1);
        }
    }
}

/// Register the one Enter mapping: plain Enter submits, Alt+Enter inserts a
/// soft newline.
fn bind_repl_keys(rl: &mut DefaultEditor) {
    for (key, cmd) in repl_keybindings() {
        rl.bind_sequence(key, EventHandler::Simple(cmd));
    }
}

/// The prompt readline reports back: a submitted line, the two terminal stop
/// signals, or another input failure. Keeping them distinct lets the REPL keep,
/// end, or stop itself without inspecting raw errors in the loop.
#[derive(Debug)]
enum ReplRead {
    Line(String),
    Interrupted,
    Eof,
    Failed(ReadlineError),
}

/// Classify one readline result without side effects.
fn classify_readline(result: Result<String, ReadlineError>) -> ReplRead {
    match result {
        Ok(line) => ReplRead::Line(line),
        Err(ReadlineError::Interrupted) => ReplRead::Interrupted,
        Err(ReadlineError::Eof) => ReplRead::Eof,
        Err(e) => ReplRead::Failed(e),
    }
}

/// What one prompt cycle asks the REPL loop to do next.
#[derive(Debug, PartialEq, Eq)]
enum ReplAction {
    Continue,
    Exit,
}

/// The dirty-tree confirmation prompt read at on the same line editor.
const DIRTY_PROMPT: &str = "dirty>> ";

/// One answer read at the dirty prompt, classified without side effects.
#[derive(Debug, PartialEq, Eq)]
enum DirtyAnswer {
    Choice(DirtyPolicy),
    StashUnavailable,
    Unrecognized,
}

/// Classify one line answered at the dirty prompt. Answers are trimmed and
/// matched case-insensitively; stash is only a choice when the repository has
/// an initial commit to stash against.
fn parse_dirty_answer(line: &str, stash_available: bool) -> DirtyAnswer {
    match line.trim().to_ascii_lowercase().as_str() {
        "s" | "stash" if stash_available => DirtyAnswer::Choice(DirtyPolicy::Stash),
        "s" | "stash" => DirtyAnswer::StashUnavailable,
        "c" | "continue" => DirtyAnswer::Choice(DirtyPolicy::Continue),
        "a" | "abort" => DirtyAnswer::Choice(DirtyPolicy::Abort),
        _ => DirtyAnswer::Unrecognized,
    }
}

/// One guidance line for a re-prompt, naming the answers that can be chosen
/// and explaining why stash is unavailable when there is no initial commit.
fn dirty_guidance(answer: DirtyAnswer, stash_available: bool) -> String {
    match (answer, stash_available) {
        (DirtyAnswer::StashUnavailable, _) => {
            "[WARN] Stashing requires an initial commit; answer c/continue or a/abort.".to_string()
        }
        (_, true) => {
            "[WARN] Unrecognized answer; answer s/stash, c/continue, or a/abort.".to_string()
        }
        (_, false) => {
            "[WARN] Unrecognized answer; answer c/continue or a/abort (stashing requires an \
             initial commit)."
                .to_string()
        }
    }
}

/// What one classified read at the dirty prompt asks the prompt loop to do.
#[derive(Debug, PartialEq, Eq)]
enum DirtyPromptDecision {
    Choice(DirtyPolicy),
    Reprompt(DirtyAnswer),
    Cancelled,
    Abort,
}

/// Classify one readline outcome at the dirty prompt. Ctrl-C cancels back to
/// plan>>, while end of input and read errors take the abort path.
fn dirty_prompt_decision(read: ReplRead, stash_available: bool) -> DirtyPromptDecision {
    match read {
        ReplRead::Line(line) => match parse_dirty_answer(&line, stash_available) {
            DirtyAnswer::Choice(choice) => DirtyPromptDecision::Choice(choice),
            answer => DirtyPromptDecision::Reprompt(answer),
        },
        ReplRead::Interrupted => DirtyPromptDecision::Cancelled,
        ReplRead::Eof | ReplRead::Failed(_) => DirtyPromptDecision::Abort,
    }
}

/// Drive the dirty prompt from classified reads: the chosen policy, or none
/// when Ctrl-C cancelled back to plan>> without applying any choice. Answers
/// are never added to REPL history.
fn drive_dirty_prompt<F>(stash_available: bool, mut next_read: F) -> Option<DirtyPolicy>
where
    F: FnMut() -> ReplRead,
{
    loop {
        match dirty_prompt_decision(next_read(), stash_available) {
            DirtyPromptDecision::Choice(choice) => return Some(choice),
            DirtyPromptDecision::Cancelled => return None,
            DirtyPromptDecision::Abort => return Some(DirtyPolicy::Abort),
            DirtyPromptDecision::Reprompt(answer) => {
                let _ = status::shared().stdout_log(&dirty_guidance(answer, stash_available));
            }
        }
    }
}

/// Ask for the dirty-tree policy at `dirty>> ` on the same editor. Ctrl-C
/// cancels back to `plan>>`, end of input and read errors abort, and an
/// answer is never recorded in history.
fn prompt_dirty_choice(rl: &mut DefaultEditor, stash_available: bool) -> Option<DirtyPolicy> {
    drive_dirty_prompt(stash_available, || {
        classify_readline(rl.readline(DIRTY_PROMPT))
    })
}

/// The nonempty trimmed input, or none for blank and whitespace-only lines.
/// Blank lines are not history entries and never reach the pipeline.
fn normalized_input(line: &str) -> Option<&str> {
    let input = line.trim();
    if input.is_empty() { None } else { Some(input) }
}

/// The fatal stderr line for a pipeline outcome, or none for the two outcomes
/// that keep or end the REPL normally. Retry and Complete are not failures.
fn fatal_message(step: &Step) -> Option<String> {
    if let Step::WriteFailed { artifact, error } = step {
        return Some(format!(
            "[ERROR] Could not write the {} to .ejaj: {}",
            artifact, error
        ));
    }
    if let Step::SummaryFailed { reason } = step {
        return Some(format!("[ERROR] Could not summarise the run: {}", reason));
    }
    if let Step::GitFailed { stage, reason } = step {
        return Some(git_failure_message(stage, reason));
    }
    None
}

/// Git failures share one shape, except the preflight that refuses to start
/// the run and therefore gets its own wording.
fn git_failure_message(stage: &str, reason: &str) -> String {
    if stage == "preflight" {
        format!("[ERROR] Cannot start the run: Git preflight failed: {reason}")
    } else {
        format!("[ERROR] Could not {stage} the run's changes: {reason}")
    }
}

/// One prompt cycle dispatch: hand a submitted line to the injected handler
/// unchanged, or select continue or exit without calling it.
fn repl_cycle_action<F>(read: ReplRead, handle_line: F) -> ReplAction
where
    F: FnOnce(&str) -> ReplAction,
{
    match read {
        ReplRead::Line(line) => handle_line(&line),
        ReplRead::Interrupted => ReplAction::Continue,
        ReplRead::Eof => ReplAction::Exit,
        ReplRead::Failed(e) => {
            let _ = status::shared().stderr_log(&format!("[ERROR] Input error: {}", e));
            ReplAction::Exit
        }
    }
}

/// One prompt cycle: read, classify, and handle the line or the stop.
fn repl_action(rl: &mut DefaultEditor, pipeline: &mut Pipeline) -> ReplAction {
    let read = classify_readline(rl.readline("plan>> "));
    repl_cycle_action(read, |line| handle_line(rl, pipeline, line))
}

/// Add one nonblank trimmed line to history and hand it to the injected ask
/// path once. A dirty working tree asks through the injected prompt before
/// anything runs; without a terminal the abort path silently keeps today's
/// fatal failure. Blank lines never reach any injected closure.
fn handle_line_with<F, G, P, T, D>(
    rl: &mut DefaultEditor,
    line: &str,
    handoff_dir: D,
    mut ask: F,
    mut apply_dirty_choice: G,
    mut prompt_choice: P,
    stdin_is_terminal: T,
) -> ReplAction
where
    D: FnOnce() -> PathBuf,
    F: FnMut(&str, &Path) -> Step,
    G: FnMut(DirtyPolicy, &str) -> Result<(), Step>,
    P: FnMut(&mut DefaultEditor, bool) -> Option<DirtyPolicy>,
    T: FnOnce() -> bool,
{
    let Some(input) = normalized_input(line) else {
        return ReplAction::Continue;
    };
    let _ = rl.add_history_entry(input);
    let dir = handoff_dir();
    let step = ask(input, &dir);
    let (summary, changes, stash_available) = match step {
        Step::NeedsDirtyChoice {
            summary,
            changes,
            stash_available,
        } => (summary, changes, stash_available),
        other => return handle_step(other),
    };
    if !stdin_is_terminal() {
        let fatal = match apply_dirty_choice(DirtyPolicy::Abort, &changes) {
            Err(step) => step,
            Ok(()) => Step::Retry,
        };
        return handle_step(fatal);
    }
    let _ = status::shared().stdout_log(&summary);
    let Some(choice) = prompt_choice(rl, stash_available) else {
        return ReplAction::Continue;
    };
    let next = match apply_dirty_choice(choice, &changes) {
        Ok(()) => ask(input, &dir),
        Err(step) => step,
    };
    handle_step(next)
}

/// Add one nonblank trimmed line to history and hand it to the pipeline once.
/// A dirty working tree asks at the REPL's own prompt before anything runs;
/// without a terminal the abort path silently keeps today's fatal failure.
fn handle_line(rl: &mut DefaultEditor, pipeline: &mut Pipeline, line: &str) -> ReplAction {
    let pipeline = RefCell::new(pipeline);
    handle_line_with(
        rl,
        line,
        handoff_dir,
        |input, dir| pipeline.borrow_mut().ask(input, dir),
        |choice, changes| pipeline.borrow_mut().apply_dirty_choice(choice, changes),
        prompt_dirty_choice,
        || std::io::stdin().is_terminal(),
    )
}

/// Log the one fatal line a failed step maps to and exit, or keep going for a
/// retry / stop for completion.
fn handle_step(step: Step) -> ReplAction {
    if let Some(line) = fatal_message(&step) {
        let _ = status::shared().stderr_log(&line);
        exit(1);
    }
    match step {
        Step::Complete => ReplAction::Exit,
        _ => ReplAction::Continue,
    }
}

/// The interactive loop: every cycle either returns to the prompt or ends it.
fn run_repl(rl: &mut DefaultEditor, pipeline: &mut Pipeline) {
    loop {
        if repl_action(rl, pipeline) == ReplAction::Exit {
            break;
        }
    }
}

/// The one usage line printed for any unsupported command-line form.
const CLI_USAGE: &str =
    "Usage: ejaj [--dirty=stash|continue|abort] [--metrics [ejaj-dir]] [--diagnose [path]]";

/// The accepted command-line flag for the offline metrics request.
const METRICS_FLAG: &str = "--metrics";

/// The accepted command-line flag for the read-only diagnostic request.
const DIAGNOSE_FLAG: &str = "--diagnose";

/// The accepted command-line prefix for the interactive dirty-tree policy.
const DIRTY_FLAG_PREFIX: &str = "--dirty=";

/// What the command line asks the process to do.
#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    /// The interactive startup, with an optional explicit dirty-tree policy
    /// supplied by `--dirty=<policy>`.
    Interactive(Option<DirtyPolicy>),
    /// An offline metrics request. The optional directory is the corpus to
    /// scan; no directory selects the project's own `.ejaj` directory.
    Metrics(Option<PathBuf>),
    /// A read-only diagnostic request. The optional path is the session or
    /// corpus to diagnose; no path selects the project's own `.ejaj` corpus.
    Diagnose(Option<PathBuf>),
}

/// The reason a command line is rejected: every unsupported form carries the
/// same one-line usage guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CliUsageError;

impl CliUsageError {
    /// The usage line for this rejection.
    fn message(self) -> &'static str {
        CLI_USAGE
    }
}

/// Classify the process arguments without reading the environment, loading
/// `.env`, resolving the project root or changing the working directory.
///
/// The interactive forms are no arguments and exactly one
/// `--dirty=<stash|continue|abort>` argument with its exact lowercase value.
/// The offline forms are `--metrics`, `--metrics <dir>`, `--diagnose`, and
/// `--diagnose <path>`. A directory or path is used as supplied -- relative
/// paths stay relative to the process working directory -- and is never
/// required to be UTF-8. Anything else is a usage error.
fn parse_cli_args(args: &[OsString]) -> Result<CliAction, CliUsageError> {
    match args {
        [] => Ok(CliAction::Interactive(None)),
        [flag] if flag == OsStr::new(METRICS_FLAG) => Ok(CliAction::Metrics(None)),
        [flag, directory] if flag == OsStr::new(METRICS_FLAG) && !is_flag(directory) => {
            Ok(CliAction::Metrics(Some(PathBuf::from(directory))))
        }
        [flag] if flag == OsStr::new(DIAGNOSE_FLAG) => Ok(CliAction::Diagnose(None)),
        [flag, path] if flag == OsStr::new(DIAGNOSE_FLAG) && !is_flag(path) => {
            Ok(CliAction::Diagnose(Some(PathBuf::from(path))))
        }
        [argument] => match dirty_policy_from_argument(argument) {
            Some(policy) => Ok(CliAction::Interactive(Some(policy))),
            None => Err(CliUsageError),
        },
        _ => Err(CliUsageError),
    }
}

/// Parse one standalone `--dirty=<stash|continue|abort>` argument. The value
/// after the first `=` must be one of the exact lowercase policy names.
fn dirty_policy_from_argument(argument: &OsStr) -> Option<DirtyPolicy> {
    let value = argument.to_str()?.strip_prefix(DIRTY_FLAG_PREFIX)?;
    match value {
        "stash" => Some(DirtyPolicy::Stash),
        "continue" => Some(DirtyPolicy::Continue),
        "abort" => Some(DirtyPolicy::Abort),
        _ => None,
    }
}

/// Whether one argument would be parsed as a flag, which makes it invalid as
/// an explicit metrics directory. Non-UTF-8 values cannot begin with the ASCII
/// `-`, so the decision is made on the encoded bytes rather than by requiring
/// the path to be text.
fn is_flag(argument: &OsStr) -> bool {
    argument.as_encoded_bytes().first() == Some(&b'-')
}

/// Print the offline metrics scorecard for one corpus, or the one diagnostic
/// that explains why it could not be scanned. A metrics request ends here: no
/// dotenv load, provider configuration, project-root entry or REPL setup runs
/// for an offline report.
fn run_metrics(directory: Option<PathBuf>) {
    let target = directory.unwrap_or_else(|| PathBuf::from(project_root()).join(".ejaj"));
    match ejaj::metrics::render_corpus_report(&target) {
        Ok(report) => {
            let _ = status::shared().stdout_markdown(report.trim_end_matches('\n'));
        }
        Err(error) => {
            let _ = status::shared().stderr_log(&format!(
                "[ERROR] Could not read the metrics corpus at {}: {}",
                target.display(),
                error
            ));
            exit(1);
        }
    }
}

/// The explicit diagnostic target resolved from the directory the process is
/// working in at validation time. An absolute path is already final.
fn absolute_diagnose_target(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    env::current_dir().map_or_else(|_| path.to_path_buf(), |directory| directory.join(path))
}

/// Validate an explicit diagnostic target before any dotenv load or provider
/// configuration. The supplied path is reported exactly as typed even though
/// the resolved absolute path is what gets checked and later re-resolved after
/// the project root is entered. No explicit path has nothing to validate.
fn validate_diagnose_target(path: Option<&Path>) -> Option<PathBuf> {
    let supplied = path?;
    let absolute = absolute_diagnose_target(supplied);
    if let Err(error) = ejaj::metrics::resolve_diagnose_target(Some(&absolute)) {
        let _ = status::shared().stderr_log(&format!(
            "[ERROR] Could not diagnose the target at {}: {}",
            supplied.display(),
            error
        ));
        exit(1);
    }
    Some(absolute)
}

/// Open the diagnostic session at the project root, or leave with the one
/// Git preflight diagnostic when the root cannot host a session.
fn open_diagnose_session(config: &Config, root: &str, scope: &str) -> Session {
    match Session::open_session(config, Path::new(root), scope) {
        Ok(session) => session,
        Err(reason) => {
            let _ = status::shared().stderr_log(&format!(
                "[ERROR] Cannot start the diagnose session: Git preflight failed: {reason}"
            ));
            exit(1);
        }
    }
}

/// Resolve the target the first turn inspects after the project root is in
/// effect: an explicit path is re-resolved from its absolute form, while no
/// path selects the project root's own `.ejaj` corpus. A target that became
/// unreadable after validation keeps the pre-configuration diagnostic shape.
fn resolve_entered_diagnose_target(
    supplied: Option<&Path>,
    absolute: Option<&Path>,
) -> DiagnoseTarget {
    match ejaj::metrics::resolve_diagnose_target(absolute) {
        Ok(target) => target,
        Err(error) => {
            let label = supplied.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
            let _ = status::shared().stderr_log(&format!(
                "[ERROR] Could not diagnose the target at {}: {}",
                label.display(),
                error
            ));
            exit(1);
        }
    }
}

/// Render the diagnostic digest the startup kickoff embeds, enriching it with
/// semantic corpus triage when the resolved classifier can pay off, or leave
/// with the one pinned diagnostic naming the target path that could not be
/// rendered.
fn render_diagnose_digest(target: &DiagnoseTarget, config: &Config) -> String {
    match ejaj::metrics::render_enriched_diagnostic_digest(target, config) {
        Ok(digest) => digest,
        Err(error) => {
            let _ = status::shared().stderr_log(&format!(
                "[ERROR] Could not render the diagnostic digest for {}: {}",
                target.path().display(),
                error
            ));
            exit(1);
        }
    }
}

/// Send the diagnostic kickoff as the session's first turn. The digest is
/// embedded verbatim and in full; only the model's own turn ending continues
/// startup, while a failed turn leaves with the shared failure label.
fn run_first_diagnose_turn(session: &mut Session, label: &str, digest: &str) {
    match session.ask(&ejaj::prompts::diagnostic_kickoff(label, digest)) {
        Outcome::TurnEnd => {}
        Outcome::Failed(kind) => {
            let _ = status::shared()
                .stderr_log(&format!("[ERROR] Diagnose turn failed: {}", kind.label()));
            exit(1);
        }
    }
}

/// The prompt every follow-up diagnostic turn reads at.
const DIAGNOSE_PROMPT: &str = "diagnose>> ";

/// The action and optional warning one follow-up diagnostic turn asks for.
/// A failed turn keeps the prompt and reports exactly one warning naming the
/// failure label; a turn that ended normally continues silently.
fn diagnose_turn_result(outcome: Outcome) -> (ReplAction, Option<String>) {
    match outcome {
        Outcome::TurnEnd => (ReplAction::Continue, None),
        Outcome::Failed(kind) => (
            ReplAction::Continue,
            Some(format!(
                "[WARN] Diagnose turn failed: {}; the diagnose>> prompt remains available.",
                kind.label()
            )),
        ),
    }
}

/// One diagnose prompt cycle: a submitted line is handled at the diagnose>>
/// seam, an interruption keeps the prompt, and end of input or any other
/// readline failure ends the loop without a fatal line.
fn diagnose_repl_action<F>(read: ReplRead, rl: &mut DefaultEditor, ask: F) -> ReplAction
where
    F: FnOnce(&str) -> Outcome,
{
    match read {
        ReplRead::Line(line) => handle_diagnose_line(rl, &line, ask),
        ReplRead::Interrupted => ReplAction::Continue,
        ReplRead::Eof | ReplRead::Failed(_) => ReplAction::Exit,
    }
}

/// Add one nonblank trimmed line to history and send it as one follow-up
/// diagnostic turn. A blank line never reaches the ask path; a failed turn
/// warns and keeps the prompt.
fn handle_diagnose_line<F>(rl: &mut DefaultEditor, line: &str, ask: F) -> ReplAction
where
    F: FnOnce(&str) -> Outcome,
{
    let Some(input) = normalized_input(line) else {
        return ReplAction::Continue;
    };
    let _ = rl.add_history_entry(input);
    let (action, warning) = diagnose_turn_result(ask(input));
    if let Some(warning) = warning {
        let _ = status::shared().stderr_log(&warning);
    }
    action
}

/// The diagnose follow-up loop: every cycle reads at the diagnose>> prompt
/// until end of input or another readline failure ends it.
fn run_diagnose_repl(rl: &mut DefaultEditor, session: &mut Session) {
    loop {
        let read = classify_readline(rl.readline(DIAGNOSE_PROMPT));
        if diagnose_repl_action(read, rl, |input| session.ask(input)) == ReplAction::Exit {
            break;
        }
    }
}

/// The read-only diagnostic startup, after an explicit target has been
/// validated: load dotenv, resolve and report provider configuration, enter the
/// project root, open the diagnostic session, re-resolve the target beneath
/// that root, render its digest and send the first diagnostic turn. On a
/// successful turn the live session remains owned here for the REPL.
fn run_diagnose(path: Option<PathBuf>) {
    let absolute = validate_diagnose_target(path.as_deref());

    load_dotenv();
    let config = configured();
    let root = enter_project_root();
    let scope = scope_notice(&root);
    let mut session = open_diagnose_session(&config, &root, &scope);

    let target = resolve_entered_diagnose_target(path.as_deref(), absolute.as_deref());
    let digest = render_diagnose_digest(&target, &config);
    let label = target.path().display().to_string();
    run_first_diagnose_turn(&mut session, &label, &digest);

    let mut rl = line_editor();
    bind_repl_keys(&mut rl);
    run_diagnose_repl(&mut rl, &mut session);
}

fn main() {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    match parse_cli_args(&args) {
        Ok(CliAction::Interactive(dirty_policy)) => start_interactive(dirty_policy),
        Ok(CliAction::Metrics(directory)) => run_metrics(directory),
        Ok(CliAction::Diagnose(path)) => run_diagnose(path),
        Err(error) => {
            let _ = status::shared().stderr_log(&format!("[ERROR] {}", error.message()));
            exit(1);
        }
    }
}

/// The ordinary startup, in its established order: load dotenv, resolve and
/// report provider configuration, enter the project root, then run the
/// interactive loop.
fn start_interactive(dirty_policy: Option<DirtyPolicy>) {
    load_dotenv();

    let config = configured();

    // The agent works inside one directory. Resolve it once and hand it to
    // every system prompt so the model never has to guess where "here" is --
    // and never wanders outside it. Entering it here keeps the established
    // startup order and the exact fatal diagnostic.
    let root = enter_project_root();
    let scope = scope_notice(&root);

    // One pipeline for the process: the plan agent, the spec and tickets passes,
    // the triage pass, the ticket queue, the review pass and the change-summary
    // pass. The plan agent's transcript lives for the whole process: the
    // interview continues across every REPL line. Each handoff runs one fresh
    // spec pass, one fresh tickets pass and one fresh triage pass, writing
    // plan.md, spec.md, ticket-triage.md and one file per ticket into the same
    // .ejaj/<timestamp>/ directory -- nothing is carried over from an earlier
    // pass. The triage pass reads the original draft set and never changes it;
    // the code agent is driven only by the queue, gets a fresh transcript seeded
    // with one ticket's own rendered text, and nothing is carried between
    // tickets. No transcript is ever replayed under another agent's system
    // prompt: every handoff payload crosses its boundary as a typed object --
    // the plan at the plan/spec boundary, the specification at the spec/tickets
    // boundary, the ticket set at the tickets/queue boundary and the triage
    // report at the triage/queue boundary -- and is rendered to markdown only
    // inside the pipeline, where the documents are produced.
    // The resolved root travels with the pipeline: every invocation runs its
    // Git preflight there first, so no agent starts on a tree that is not
    // clean. project_root() falls back to the cwd when it cannot find a
    // repository, but that fallback is a best-effort root, not a statement that
    // a non-repository directory is valid: the preflight refuses one.
    let mut pipeline = Pipeline::new(&config, &scope, &root);
    if let Some(policy) = dirty_policy {
        pipeline = pipeline.with_dirty_policy(policy);
    }

    // A real line editor and the one Enter mapping from repl_keybindings.
    let mut rl = line_editor();
    bind_repl_keys(&mut rl);

    // The prompt is always plan>> : every user line goes to the plan agent.
    // A stopped queue starts again only through a new finish_plan on a revised
    // plan, which runs a fresh spec pass, a fresh tickets pass and the queue
    // once more, so the prompt never lies about who is listening.
    run_repl(&mut rl, &mut pipeline);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ejaj::loops::FailureKind;
    use std::fs;
    use std::io;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn when_tracking_given_first_dotenv_key_then_records_pair_without_warning() {
        let mut seen: Vec<String> = Vec::new();

        let (pair, warning) =
            track_dotenv_pair(("KEY".to_string(), "first".to_string()), &mut seen);

        assert_eq!(
            pair,
            ("KEY".to_string(), "first".to_string()),
            "the parsed pair is preserved for environment application"
        );
        assert_eq!(warning, None, "a first definition is not a duplicate");
        assert_eq!(
            seen,
            vec!["KEY".to_string()],
            "the first definition is recorded as seen"
        );
    }

    #[test]
    fn when_tracking_given_repeated_dotenv_key_then_returns_warning_and_updates_seen_keys() {
        let mut seen: Vec<String> = vec!["KEY".to_string()];

        let (pair, warning) =
            track_dotenv_pair(("KEY".to_string(), "second".to_string()), &mut seen);

        assert_eq!(
            pair,
            ("KEY".to_string(), "second".to_string()),
            "the parsed pair is preserved for environment application"
        );
        assert_eq!(
            warning.as_deref(),
            Some(
                "[WARN] .env sets KEY more than once; the first value wins and later ones are \
                 ignored. Comment out the provider block you are not using."
            ),
            "a repeated definition reports the existing duplicate warning"
        );
        assert_eq!(
            seen,
            vec!["KEY".to_string(), "KEY".to_string()],
            "every successful occurrence is recorded as seen"
        );
    }

    #[test]
    fn when_pressing_enter_given_plain_or_alt_modifier_then_submits_or_inserts_soft_newline() {
        let bindings = repl_keybindings();

        assert_eq!(
            bindings,
            [
                (KeyEvent(KeyCode::Enter, Modifiers::NONE), Cmd::AcceptLine),
                (KeyEvent(KeyCode::Enter, Modifiers::ALT), Cmd::Newline),
            ],
            "plain Enter submits the prompt and Alt+Enter inserts a soft newline"
        );
        assert_eq!(bindings.len(), 2, "exactly two bindings, in order");
        assert_eq!(
            bindings[0],
            (KeyEvent(KeyCode::Enter, Modifiers::NONE), Cmd::AcceptLine),
            "plain Enter submits the prompt"
        );
        assert_eq!(
            bindings[1],
            (KeyEvent(KeyCode::Enter, Modifiers::ALT), Cmd::Newline),
            "Alt+Enter inserts a soft newline"
        );
    }

    #[test]
    fn when_formatting_given_each_fatal_pipeline_outcome_then_returns_expected_error() {
        let cases = [
            (
                Step::WriteFailed {
                    artifact: "plan",
                    error: io::Error::other("disk full"),
                },
                "[ERROR] Could not write the plan to .ejaj: disk full",
            ),
            (
                Step::SummaryFailed {
                    reason: "the agent returned nothing".to_string(),
                },
                "[ERROR] Could not summarise the run: the agent returned nothing",
            ),
            (
                Step::GitFailed {
                    stage: "preflight",
                    reason: "the working tree is dirty".to_string(),
                },
                "[ERROR] Cannot start the run: Git preflight failed: the working tree is dirty",
            ),
            (
                Step::GitFailed {
                    stage: "commit",
                    reason: "nothing was staged".to_string(),
                },
                "[ERROR] Could not commit the run's changes: nothing was staged",
            ),
            (
                Step::GitFailed {
                    stage: "push",
                    reason: "the branch could not be published".to_string(),
                },
                "[ERROR] Could not push the run's changes: the branch could not be published",
            ),
        ];

        for (step, expected) in cases {
            assert_eq!(
                fatal_message(&step).as_deref(),
                Some(expected),
                "unexpected fatal message for {expected:?}"
            );
        }

        assert_eq!(
            fatal_message(&Step::NeedsDirtyChoice {
                summary: "untracked (1):\n?? left-behind.txt".to_string(),
                changes: "?? left-behind.txt\n".to_string(),
                stash_available: true,
            }),
            None,
            "a dirty-choice step is never fatal by itself"
        );
    }

    #[test]
    fn when_finishing_given_retry_or_completion_then_has_no_fatal_message() {
        assert_eq!(
            fatal_message(&Step::Retry),
            None,
            "a retry returns to the prompt without a fatal line"
        );
        assert_eq!(
            fatal_message(&Step::Complete),
            None,
            "completion exits without a fatal line"
        );
    }

    #[test]
    fn when_finishing_given_a_dirty_choice_step_then_has_no_fatal_message() {
        assert_eq!(
            fatal_message(&Step::NeedsDirtyChoice {
                summary: "untracked (1):\n?? left-behind.txt".to_string(),
                changes: "?? left-behind.txt\n".to_string(),
                stash_available: false,
            }),
            None,
            "an askable dirty choice continues without a fatal line"
        );
    }

    #[test]
    fn when_answering_dirty_prompt_given_accepted_spellings_then_returns_choice() {
        let cases = [
            ("s", DirtyPolicy::Stash),
            ("  S  ", DirtyPolicy::Stash),
            ("stash", DirtyPolicy::Stash),
            ("STASH", DirtyPolicy::Stash),
            ("  StAsH\t", DirtyPolicy::Stash),
            ("c", DirtyPolicy::Continue),
            ("\tC\n", DirtyPolicy::Continue),
            ("continue", DirtyPolicy::Continue),
            ("Continue", DirtyPolicy::Continue),
            ("  CONTINUE  ", DirtyPolicy::Continue),
            ("a", DirtyPolicy::Abort),
            (" A ", DirtyPolicy::Abort),
            ("abort", DirtyPolicy::Abort),
            ("AbOrT", DirtyPolicy::Abort),
            ("  abort\t", DirtyPolicy::Abort),
        ];

        for (line, expected) in cases {
            assert_eq!(
                parse_dirty_answer(line, true),
                DirtyAnswer::Choice(expected),
                "answer {line:?} must select {expected:?}"
            );
        }
    }

    #[test]
    fn when_answering_dirty_prompt_given_unrecognized_or_unavailable_stash_then_reprompts() {
        for line in ["", "   ", "x", "save", "stash!", "continue now", "c a"] {
            assert_eq!(
                parse_dirty_answer(line, true),
                DirtyAnswer::Unrecognized,
                "answer {line:?} is not an accepted dirty choice"
            );
            assert_eq!(
                parse_dirty_answer(line, false),
                DirtyAnswer::Unrecognized,
                "answer {line:?} stays unrecognized when stash is unavailable"
            );
        }

        for line in ["s", " S ", "stash", "STASH"] {
            assert_eq!(
                parse_dirty_answer(line, false),
                DirtyAnswer::StashUnavailable,
                "answer {line:?} cannot stash without an initial commit"
            );
        }

        assert_eq!(
            parse_dirty_answer("continue", false),
            DirtyAnswer::Choice(DirtyPolicy::Continue),
            "continue stays choosable when stash is unavailable"
        );
        assert_eq!(
            parse_dirty_answer("abort", false),
            DirtyAnswer::Choice(DirtyPolicy::Abort),
            "abort stays choosable when stash is unavailable"
        );

        let mut reads = vec![
            classify_readline(Ok("maybe".to_string())),
            classify_readline(Ok("continue".to_string())),
        ]
        .into_iter();
        let chosen = drive_dirty_prompt(true, || reads.next().expect("a scripted dirty answer"));
        assert_eq!(
            chosen,
            Some(DirtyPolicy::Continue),
            "an unrecognized answer re-prompts until a later accepted answer"
        );

        let mut reads = vec![
            classify_readline(Ok("stash".to_string())),
            classify_readline(Ok("abort".to_string())),
        ]
        .into_iter();
        let chosen = drive_dirty_prompt(false, || reads.next().expect("a scripted dirty answer"));
        assert_eq!(
            chosen,
            Some(DirtyPolicy::Abort),
            "entering stash without an initial commit re-prompts and still accepts abort"
        );
    }

    #[test]
    fn when_prompting_given_eof_error_or_interruption_then_aborts_or_cancels() {
        let eof = drive_dirty_prompt(true, || classify_readline(Err(ReadlineError::Eof)));
        assert_eq!(
            eof,
            Some(DirtyPolicy::Abort),
            "end of input at the dirty prompt takes the abort path"
        );

        let failed = drive_dirty_prompt(false, || {
            classify_readline(Err(ReadlineError::Io(io::Error::other("broken pipe"))))
        });
        assert_eq!(
            failed,
            Some(DirtyPolicy::Abort),
            "a read error at the dirty prompt takes the abort path"
        );

        let interrupted =
            drive_dirty_prompt(true, || classify_readline(Err(ReadlineError::Interrupted)));
        assert_eq!(
            interrupted, None,
            "Ctrl-C at the dirty prompt cancels back to plan>> without applying a choice"
        );
    }

    #[test]
    fn when_prompting_given_a_submitted_line_then_preserves_the_entered_text() {
        match classify_readline(Ok("hello".to_string())) {
            ReplRead::Line(line) => assert_eq!(line, "hello"),
            other => panic!("expected a submitted line, got {other:?}"),
        }
    }

    #[test]
    fn when_prompting_given_interruption_or_end_of_input_then_starts_fresh_or_exits() {
        assert!(matches!(
            classify_readline(Err(ReadlineError::Interrupted)),
            ReplRead::Interrupted
        ));
        assert!(matches!(
            classify_readline(Err(ReadlineError::Eof)),
            ReplRead::Eof
        ));
    }

    #[test]
    fn when_prompting_given_another_input_error_then_preserves_it_for_reporting() {
        let classified = classify_readline(Err(ReadlineError::Io(io::Error::other("broken pipe"))));

        match classified {
            ReplRead::Failed(error) => assert!(error.to_string().contains("broken pipe")),
            other => panic!("expected an input failure, got {other:?}"),
        }
    }

    #[test]
    fn when_entering_given_an_empty_or_whitespace_line_then_ignores_it() {
        for line in ["", "   ", "\t\n "] {
            assert_eq!(
                normalized_input(line),
                None,
                "blank input {line:?} must be ignored"
            );
        }
    }

    #[test]
    fn when_entering_given_surrounded_text_then_uses_the_trimmed_prompt() {
        assert_eq!(
            normalized_input("  finish the plan  "),
            Some("finish the plan"),
            "the caller sees the trimmed line"
        );
        assert_eq!(
            normalized_input("\twake up\n"),
            Some("wake up"),
            "surrounding whitespace is removed"
        );
    }

    /// The history entries remembered by a real line editor, observed through
    /// its public accessor.
    fn remembered_lines(editor: &DefaultEditor) -> Vec<String> {
        editor
            .history()
            .iter()
            .map(|entry| entry.to_string())
            .collect()
    }

    #[test]
    fn when_a_line_is_submitted_given_blank_input_then_the_prompt_continues_without_asking() {
        let mut editor = DefaultEditor::new().expect("the test line editor is created");
        let _ = editor.add_history_entry("previous command");
        let mut asked: Vec<String> = Vec::new();
        let mut applied: Vec<(DirtyPolicy, String)> = Vec::new();
        let mut prompted: Vec<bool> = Vec::new();

        for line in ["", "   ", "\t\n "] {
            let action = handle_line_with(
                &mut editor,
                line,
                || -> PathBuf {
                    panic!("blank input {line:?} must not resolve a handoff directory")
                },
                |input: &str, _dir: &Path| -> Step {
                    asked.push(input.to_string());
                    Step::Retry
                },
                |choice: DirtyPolicy, changes: &str| -> Result<(), Step> {
                    applied.push((choice, changes.to_string()));
                    Ok(())
                },
                |_rl: &mut DefaultEditor, stash_available: bool| -> Option<DirtyPolicy> {
                    prompted.push(stash_available);
                    None
                },
                || -> bool {
                    panic!("blank input {line:?} must not check whether stdin is a terminal")
                },
            );

            assert_eq!(
                action,
                ReplAction::Continue,
                "blank input {line:?} keeps the prompt"
            );
            assert!(
                asked.is_empty(),
                "blank input {line:?} must never reach the ask path"
            );
            assert!(
                applied.is_empty(),
                "blank input {line:?} must never apply a dirty choice"
            );
            assert!(
                prompted.is_empty(),
                "blank input {line:?} must never prompt for a dirty choice"
            );
            assert_eq!(
                remembered_lines(&editor),
                vec!["previous command".to_string()],
                "blank input {line:?} must not enter history"
            );
        }
    }

    #[test]
    fn when_a_line_is_submitted_given_non_dirty_outcome_then_records_trimmed_line_and_applies_outcome()
     {
        let dummy_dir = PathBuf::from("/tmp/ejaj-handoff-fixture");
        let cases = [
            (Step::Retry, ReplAction::Continue),
            (Step::Complete, ReplAction::Exit),
        ];

        for (step, expected) in cases {
            let mut editor = DefaultEditor::new().expect("the test line editor is created");
            let mut handoff_calls = 0usize;
            let mut asks: Vec<(String, PathBuf)> = Vec::new();
            let mut applied: Vec<(DirtyPolicy, String)> = Vec::new();
            let mut prompted: Vec<bool> = Vec::new();
            let mut step = Some(step);

            let action = handle_line_with(
                &mut editor,
                "  write a plan  \n",
                || -> PathBuf {
                    handoff_calls += 1;
                    dummy_dir.clone()
                },
                |input: &str, dir: &Path| -> Step {
                    asks.push((input.to_string(), dir.to_path_buf()));
                    step.take().expect("the ask path runs once")
                },
                |choice: DirtyPolicy, changes: &str| -> Result<(), Step> {
                    applied.push((choice, changes.to_string()));
                    Ok(())
                },
                |_rl: &mut DefaultEditor, stash_available: bool| -> Option<DirtyPolicy> {
                    prompted.push(stash_available);
                    None
                },
                || -> bool {
                    panic!("a non-dirty outcome must not check whether stdin is a terminal")
                },
            );

            assert_eq!(
                action, expected,
                "the pipeline outcome decides whether the prompt continues or exits"
            );
            assert_eq!(
                asks,
                vec![("write a plan".to_string(), dummy_dir.clone())],
                "the trimmed line and handoff directory reach the ask path exactly once"
            );
            assert_eq!(
                handoff_calls, 1,
                "the handoff directory is resolved exactly once"
            );
            assert_eq!(
                remembered_lines(&editor),
                vec!["write a plan".to_string()],
                "the trimmed line is the single history entry"
            );
            assert!(
                applied.is_empty(),
                "a non-dirty outcome must never apply a dirty choice"
            );
            assert!(
                prompted.is_empty(),
                "a non-dirty outcome must never prompt for a dirty choice"
            );
        }
    }

    fn dirty_choice(summary: &str, changes: &str, stash_available: bool) -> Step {
        Step::NeedsDirtyChoice {
            summary: summary.to_string(),
            changes: changes.to_string(),
            stash_available,
        }
    }

    fn dirty_handoff_dir() -> PathBuf {
        PathBuf::from("/tmp/ejaj-dirty-tree-fixture")
    }

    struct DirtyLineRun {
        action: ReplAction,
        handoff_calls: usize,
        asks: Vec<(String, PathBuf)>,
        applied: Vec<(DirtyPolicy, String)>,
        prompted: Vec<bool>,
        history: Vec<String>,
    }

    fn run_dirty_line(
        line: &str,
        steps: Vec<Step>,
        apply_results: Vec<Result<(), Step>>,
        prompt_results: Vec<Option<DirtyPolicy>>,
        stdin_is_terminal: bool,
    ) -> DirtyLineRun {
        let mut editor = DefaultEditor::new().expect("the test line editor is created");
        let mut handoff_calls = 0usize;
        let mut asks: Vec<(String, PathBuf)> = Vec::new();
        let mut applied: Vec<(DirtyPolicy, String)> = Vec::new();
        let mut prompted: Vec<bool> = Vec::new();
        let mut steps = steps.into_iter();
        let mut apply_results = apply_results.into_iter();
        let mut prompt_results = prompt_results.into_iter();

        let action = handle_line_with(
            &mut editor,
            line,
            || {
                handoff_calls += 1;
                dirty_handoff_dir()
            },
            |input: &str, dir: &Path| {
                asks.push((input.to_string(), dir.to_path_buf()));
                steps.next().unwrap_or(Step::Retry)
            },
            |choice: DirtyPolicy, changes: &str| {
                applied.push((choice, changes.to_string()));
                apply_results.next().unwrap_or(Ok(()))
            },
            |_rl: &mut DefaultEditor, stash_available: bool| {
                prompted.push(stash_available);
                prompt_results.next().unwrap_or(None)
            },
            || stdin_is_terminal,
        );

        DirtyLineRun {
            action,
            handoff_calls,
            asks,
            applied,
            prompted,
            history: remembered_lines(&editor),
        }
    }

    #[test]
    fn when_a_dirty_tree_needs_a_choice_given_no_terminal_then_aborts_without_prompting() {
        let summary = "untracked (1):\n?? left-behind.txt";
        let changes = "?? left-behind.txt\n";
        let cases = [
            (true, Err(Step::Retry), ReplAction::Continue),
            (true, Ok(()), ReplAction::Continue),
            (false, Err(Step::Complete), ReplAction::Exit),
        ];

        for (stash_available, apply_result, expected) in cases {
            let run = run_dirty_line(
                "  continue the run  \n",
                vec![dirty_choice(summary, changes, stash_available)],
                vec![apply_result],
                Vec::new(),
                false,
            );

            assert_eq!(
                run.action, expected,
                "the applied outcome decides whether the prompt continues or exits"
            );
            assert_eq!(
                run.asks,
                vec![("continue the run".to_string(), dirty_handoff_dir())],
                "the pipeline is asked exactly once with the trimmed input and resolved directory"
            );
            assert_eq!(
                run.applied,
                vec![(DirtyPolicy::Abort, changes.to_string())],
                "the non-terminal path aborts once with the exact changes string"
            );
            assert!(
                run.prompted.is_empty(),
                "a non-terminal stdin must never prompt for a dirty choice"
            );
            assert_eq!(
                run.handoff_calls, 1,
                "the handoff directory is resolved exactly once"
            );
            assert_eq!(
                run.history,
                vec!["continue the run".to_string()],
                "the trimmed line is the single history entry"
            );
        }
    }

    #[test]
    fn when_a_dirty_tree_needs_a_choice_given_terminal_and_no_choice_then_continues_without_applying()
     {
        let summary = "untracked (1):\n?? left-behind.txt";
        let changes = "?? left-behind.txt\n";

        for stash_available in [true, false] {
            let run = run_dirty_line(
                "  ship the plan  \n",
                vec![dirty_choice(summary, changes, stash_available)],
                Vec::new(),
                vec![None],
                true,
            );

            assert_eq!(
                run.action,
                ReplAction::Continue,
                "cancelling the dirty prompt returns to the prompt"
            );
            assert_eq!(
                run.prompted,
                vec![stash_available],
                "the prompt receives the step's stash availability exactly once"
            );
            assert!(
                run.applied.is_empty(),
                "cancelling the dirty prompt must never apply a choice"
            );
            assert_eq!(
                run.asks,
                vec![("ship the plan".to_string(), dirty_handoff_dir())],
                "the pipeline is asked exactly once with the trimmed input and resolved directory"
            );
            assert_eq!(
                run.handoff_calls, 1,
                "the handoff directory is resolved exactly once"
            );
            assert_eq!(
                run.history,
                vec!["ship the plan".to_string()],
                "the trimmed line is the single history entry"
            );
        }
    }

    #[test]
    fn when_a_choice_is_applied_given_success_then_the_pipeline_is_asked_again() {
        let summary = "untracked (1):\n?? left-behind.txt";
        let changes = "?? left-behind.txt\n";
        let cases = [
            (DirtyPolicy::Continue, Step::Retry, ReplAction::Continue),
            (DirtyPolicy::Stash, Step::Complete, ReplAction::Exit),
        ];

        for (choice, second_step, expected) in cases {
            let run = run_dirty_line(
                "\t settle the tree \n",
                vec![dirty_choice(summary, changes, true), second_step],
                vec![Ok(())],
                vec![Some(choice)],
                true,
            );

            assert_eq!(
                run.action, expected,
                "the second pipeline outcome decides whether the prompt continues or exits"
            );
            assert_eq!(
                run.applied,
                vec![(choice, changes.to_string())],
                "the chosen policy is applied once with the exact changes string"
            );
            assert_eq!(
                run.asks,
                vec![
                    ("settle the tree".to_string(), dirty_handoff_dir()),
                    ("settle the tree".to_string(), dirty_handoff_dir()),
                ],
                "the pipeline is asked exactly twice with the same trimmed input and directory"
            );
            assert_eq!(
                run.prompted,
                vec![true],
                "the prompt receives the step's stash availability exactly once"
            );
            assert_eq!(
                run.handoff_calls, 1,
                "the handoff directory is resolved exactly once"
            );
            assert_eq!(
                run.history,
                vec!["settle the tree".to_string()],
                "the re-ask does not add a second history entry"
            );
        }
    }

    #[test]
    fn when_a_choice_is_applied_given_failure_then_the_pipeline_is_not_asked_again() {
        let summary = "untracked (1):\n?? left-behind.txt";
        let changes = "?? left-behind.txt\n";
        let run = run_dirty_line(
            "  rescue the run  \n",
            vec![dirty_choice(summary, changes, true)],
            vec![Err(Step::Retry)],
            vec![Some(DirtyPolicy::Abort)],
            true,
        );

        assert_eq!(
            run.action,
            ReplAction::Continue,
            "the failed application's step decides the next prompt action"
        );
        assert_eq!(
            run.applied,
            vec![(DirtyPolicy::Abort, changes.to_string())],
            "the chosen abort policy is applied once with the exact changes string"
        );
        assert_eq!(
            run.prompted,
            vec![true],
            "the prompt receives the step's stash availability exactly once"
        );
        assert_eq!(
            run.asks,
            vec![("rescue the run".to_string(), dirty_handoff_dir())],
            "a failed application must not ask the pipeline again"
        );
        assert_eq!(
            run.handoff_calls, 1,
            "the handoff directory is resolved exactly once"
        );
        assert_eq!(
            run.history,
            vec!["rescue the run".to_string()],
            "the trimmed line is the single history entry"
        );
    }

    #[test]
    fn when_cli_arguments_are_parsed_given_supported_forms_then_selects_interactive_or_metrics_action()
     {
        assert_eq!(
            parse_cli_args(&[]),
            Ok(CliAction::Interactive(None)),
            "no arguments keep the interactive startup"
        );

        assert_eq!(
            parse_cli_args(&[OsString::from("--metrics")]),
            Ok(CliAction::Metrics(None)),
            "--metrics alone selects the default corpus"
        );

        assert_eq!(
            parse_cli_args(&[
                OsString::from("--metrics"),
                OsString::from("relative/corpus")
            ]),
            Ok(CliAction::Metrics(Some(PathBuf::from("relative/corpus")))),
            "an explicit relative directory is kept as given"
        );

        assert_eq!(
            parse_cli_args(&[
                OsString::from("--metrics"),
                OsString::from("/var/tmp/corpus")
            ]),
            Ok(CliAction::Metrics(Some(PathBuf::from("/var/tmp/corpus")))),
            "an explicit absolute directory is kept as given"
        );

        #[cfg(unix)]
        {
            let non_utf8 =
                OsString::from_vec(vec![b'm', b'e', b't', b'r', b'i', b'c', b's', b'-', 0xff]);
            assert_eq!(
                parse_cli_args(&[OsString::from("--metrics"), non_utf8.clone()]),
                Ok(CliAction::Metrics(Some(PathBuf::from(non_utf8)))),
                "a non-UTF-8 explicit directory survives as a path"
            );
        }
    }

    #[test]
    fn when_cli_arguments_are_parsed_given_diagnose_forms_then_selects_diagnose_action() {
        assert_eq!(
            parse_cli_args(&[OsString::from("--diagnose")]),
            Ok(CliAction::Diagnose(None)),
            "bare --diagnose selects the default diagnostic target"
        );

        assert_eq!(
            parse_cli_args(&[
                OsString::from("--diagnose"),
                OsString::from("relative/corpus")
            ]),
            Ok(CliAction::Diagnose(Some(PathBuf::from("relative/corpus")))),
            "an explicit relative diagnostic path is kept as given"
        );

        assert_eq!(
            parse_cli_args(&[
                OsString::from("--diagnose"),
                OsString::from("/var/tmp/corpus")
            ]),
            Ok(CliAction::Diagnose(Some(PathBuf::from("/var/tmp/corpus")))),
            "an explicit absolute diagnostic path is kept as given"
        );

        #[cfg(unix)]
        {
            let non_utf8 =
                OsString::from_vec(vec![b'd', b'i', b'a', b'g', b'n', b'o', b's', b'e', 0xff]);
            assert_eq!(
                parse_cli_args(&[OsString::from("--diagnose"), non_utf8.clone()]),
                Ok(CliAction::Diagnose(Some(PathBuf::from(non_utf8)))),
                "a non-UTF-8 explicit diagnostic path survives as a path"
            );
        }
    }

    #[test]
    fn when_cli_arguments_are_parsed_given_rejected_diagnose_forms_then_returns_combined_usage_error()
     {
        let invalid: &[&[&str]] = &[
            &["--diagnose", "--verbose"],
            &["--diagnose", "-"],
            &["--diagnose", "corpus", "extra"],
            &["--diagnose", "--metrics"],
            &["--diagnose", "--diagnose"],
            &["--metrics", "--diagnose"],
            &["--diagnose", "one", "two", "three"],
        ];

        for &arguments in invalid {
            let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
            match parse_cli_args(&arguments) {
                Ok(action) => panic!("{arguments:?} must be rejected, got {action:?}"),
                Err(error) => assert_eq!(
                    error.message(),
                    "Usage: ejaj [--dirty=stash|continue|abort] [--metrics [ejaj-dir]] [--diagnose [path]]",
                    "{arguments:?} must carry the combined usage line"
                ),
            }
        }
    }

    #[test]
    fn when_diagnose_prompt_cycle_given_blank_line_then_ignores_without_asking() {
        let mut editor = DefaultEditor::new().expect("the test line editor is created");

        for line in ["", "   ", "\t\n "] {
            let action =
                diagnose_repl_action(ReplRead::Line(line.to_string()), &mut editor, |_| {
                    panic!("blank input {line:?} must never reach the ask path")
                });

            assert_eq!(
                action,
                ReplAction::Continue,
                "blank input {line:?} keeps the diagnose>> prompt"
            );
        }
    }

    #[test]
    fn when_diagnose_prompt_cycle_given_successful_follow_up_then_continues_loop() {
        let mut editor = DefaultEditor::new().expect("the test line editor is created");
        let mut asked: Vec<String> = Vec::new();

        let action = diagnose_repl_action(
            ReplRead::Line("  explain the last run  \n".to_string()),
            &mut editor,
            |input| {
                asked.push(input.to_string());
                Outcome::TurnEnd
            },
        );

        assert_eq!(
            action,
            ReplAction::Continue,
            "a successful follow-up keeps the diagnose>> prompt"
        );
        assert_eq!(
            asked,
            vec!["explain the last run".to_string()],
            "the trimmed line is the one sent as the follow-up"
        );
    }

    #[test]
    fn when_diagnose_prompt_cycle_given_failed_follow_up_then_warns_and_continues_loop() {
        let (action, warning) = diagnose_turn_result(Outcome::Failed(FailureKind::Transport));

        assert_eq!(
            action,
            ReplAction::Continue,
            "a failed follow-up keeps the diagnose>> prompt"
        );
        assert_eq!(
            warning.as_deref(),
            Some(
                "[WARN] Diagnose turn failed: transport error; the diagnose>> prompt remains \
                 available."
            ),
            "a failed follow-up reports exactly the warning naming its cause"
        );
    }

    #[test]
    fn when_diagnose_prompt_cycle_given_readline_outcome_then_selects_continue_or_exit() {
        let mut editor = DefaultEditor::new().expect("the test line editor is created");
        let cases = [
            (ReplRead::Interrupted, ReplAction::Continue),
            (ReplRead::Eof, ReplAction::Exit),
            (
                ReplRead::Failed(ReadlineError::Io(io::Error::other("broken pipe"))),
                ReplAction::Exit,
            ),
        ];

        for (read, expected) in cases {
            let action = diagnose_repl_action(read, &mut editor, |_| {
                panic!("a readline outcome must not reach the ask path")
            });
            assert_eq!(
                action, expected,
                "the diagnose>> cycle must act on the readline outcome"
            );
        }
    }

    #[test]
    fn when_a_prompt_cycle_reads_given_non_line_outcome_then_selects_continue_or_exit_without_submitting() {
        let cases = [
            (ReplRead::Interrupted, ReplAction::Continue),
            (ReplRead::Eof, ReplAction::Exit),
            (
                ReplRead::Failed(ReadlineError::Io(io::Error::other("broken pipe"))),
                ReplAction::Exit,
            ),
        ];

        for (read, expected) in cases {
            let action = repl_cycle_action(read, |_| {
                panic!("a non-line outcome must not reach the line handler")
            });
            assert_eq!(
                action, expected,
                "the prompt cycle must act on the readline outcome without submitting a line"
            );
        }
    }

    #[test]
    fn when_a_prompt_cycle_reads_given_a_submitted_line_then_passes_it_unchanged_to_the_handler() {
        for expected_exit in [false, true] {
            let expected = if expected_exit {
                ReplAction::Exit
            } else {
                ReplAction::Continue
            };
            let mut received: Vec<String> = Vec::new();

            let action = repl_cycle_action(
                ReplRead::Line("  some plan  ".to_string()),
                |line| {
                    received.push(line.to_string());
                    if expected_exit {
                        ReplAction::Exit
                    } else {
                        ReplAction::Continue
                    }
                },
            );

            assert_eq!(
                received,
                vec!["  some plan  ".to_string()],
                "the handler is invoked exactly once with the untrimmed submitted line"
            );
            assert_eq!(
                action, expected,
                "the handler's returned action passes through unchanged"
            );
        }
    }

    #[test]
    fn when_cli_arguments_are_parsed_given_invalid_forms_then_returns_usage_error() {
        let invalid: &[&[&str]] = &[
            &["prompt.md"],
            &["--unknown"],
            &["-m"],
            &["one", "two"],
            &["--metrics", "--verbose"],
            &["--metrics", "-"],
            &["--metrics", "corpus", "extra"],
            &["--metrics", "one", "two", "three"],
        ];

        for &arguments in invalid {
            let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
            match parse_cli_args(&arguments) {
                Ok(action) => panic!("{arguments:?} must be rejected, got {action:?}"),
                Err(error) => assert_eq!(
                    error.message(),
                    "Usage: ejaj [--dirty=stash|continue|abort] [--metrics [ejaj-dir]] [--diagnose [path]]",
                    "{arguments:?} must carry the combined usage line"
                ),
            }
        }
    }

    #[test]
    fn when_parsing_cli_given_valid_dirty_switch_then_selects_interactive_policy() {
        let cases = [
            ("--dirty=stash", DirtyPolicy::Stash),
            ("--dirty=continue", DirtyPolicy::Continue),
            ("--dirty=abort", DirtyPolicy::Abort),
        ];

        for (flag, policy) in cases {
            assert_eq!(
                parse_cli_args(&[OsString::from(flag)]),
                Ok(CliAction::Interactive(Some(policy))),
                "{flag} alone must select the interactive action carrying its policy"
            );
        }

        assert_eq!(
            parse_cli_args(&[]),
            Ok(CliAction::Interactive(None)),
            "no arguments still select interactive with no policy"
        );
    }

    #[test]
    fn when_parsing_cli_given_invalid_dirty_switch_then_returns_usage_error() {
        let invalid: &[&[&str]] = &[
            &["--dirty"],
            &["--dirty="],
            &["--dirty=bogus"],
            &["--dirty=Stash"],
            &["--dirty=Continue"],
            &["--dirty=ABORT"],
            &["--dirty=stash", "--metrics"],
            &["--metrics", "--dirty=stash"],
            &["--dirty=stash", "--diagnose"],
            &["--diagnose", "--dirty=stash"],
            &["--dirty=stash", "extra"],
            &["--dirty=stash", "--dirty=abort"],
        ];

        for &arguments in invalid {
            let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
            match parse_cli_args(&arguments) {
                Ok(action) => panic!("{arguments:?} must be rejected, got {action:?}"),
                Err(error) => assert_eq!(
                    error.message(),
                    "Usage: ejaj [--dirty=stash|continue|abort] [--metrics [ejaj-dir]] [--diagnose [path]]",
                    "{arguments:?} must carry the combined usage line"
                ),
            }
        }
    }

    /// A fresh scratch directory for one main-startup test, unique to the
    /// process and case.
    fn main_test_scratch_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the test clock runs after the epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ejaj-main-test-{}-{nanos}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("the scratch directory should be creatable");
        dir
    }

    /// Write `count` direct child session directories, each holding one
    /// analyzed complete run with a schema-version-2 metrics document.
    fn write_complete_corpus_sessions(corpus: &Path, count: usize) {
        for index in 1..=count {
            let dir = corpus.join(format!("session-{index:02}"));
            fs::create_dir_all(&dir).expect("the session directory should be creatable");
            let metrics = ejaj::metrics::RunMetrics {
                schema_version: ejaj::metrics::METRICS_SCHEMA_VERSION,
                mode: "implement".to_string(),
                terminal_outcome: ejaj::metrics::TerminalOutcome::Complete,
                elapsed_ms: 1_500,
                ..Default::default()
            };
            fs::write(
                dir.join("metrics.json"),
                serde_json::to_vec_pretty(&metrics).expect("the run metrics should serialize"),
            )
            .expect("the run metrics should persist");
        }
    }

    /// Core entry-point behavior: with a configured classifier and a corpus of
    /// at least eight sessions, the startup routing renders the enriched digest
    /// and the first-turn kickoff carries its semantic sections.
    #[test]
    fn when_diagnose_startup_given_configured_classifier_and_large_corpus_then_kickoff_digest_carries_semantic_sections()
     {
        struct DecisionTransport;

        impl ejaj::api::Transport for DecisionTransport {
            fn send(
                &self,
                _outgoing: &ejaj::api::Outgoing,
            ) -> Result<ejaj::api::RawResponse, ejaj::api::CallError> {
                Ok(ejaj::api::RawResponse {
                    status: 200,
                    body: concat!(
                        r#"{"answers":["#,
                        r#"{"name":"silent_defect","type":"predicate","probability":0.10},"#,
                        r#"{"name":"failure_locus","type":"choice","choice":"plan_scope","confidence":1.0,"probabilities":{}},"#,
                        r#"{"name":"diagnostic_value","type":"score","score":4.0,"confidence":1.0}"#,
                        r#"],"usage":{"input_tokens":10}}"#,
                    )
                    .to_string(),
                })
            }
        }

        let root = main_test_scratch_dir("diagnose-enriched-kickoff");
        let corpus = root.join("corpus");
        write_complete_corpus_sessions(&corpus, 8);
        let target = DiagnoseTarget::Corpus(corpus.clone());
        let config = Config::new("http://mid.test/v1/chat/completions", "mid-model", None)
            .with_jeff("http://jeff.test/v1/decisions", "jeff-model", None)
            .with_transport(std::sync::Arc::new(DecisionTransport));

        let digest = render_diagnose_digest(&target, &config);
        let kickoff = ejaj::prompts::diagnostic_kickoff("corpus", &digest);

        assert!(
            kickoff.contains("## Semantic Corpus Triage"),
            "the startup kickoff carries the semantic triage section: {kickoff}"
        );
        assert!(
            kickoff.contains("- Classified sessions: 8"),
            "the startup kickoff classifies the whole corpus: {kickoff}"
        );
        assert!(
            kickoff.contains("## Flagged False-Green Sessions"),
            "the startup kickoff carries the false-green section: {kickoff}"
        );
        assert!(
            kickoff.contains("## Semantic Exemplars"),
            "the startup kickoff carries the exemplar section: {kickoff}"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
