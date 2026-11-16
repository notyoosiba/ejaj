//! The diagnostic agent: the read-only forensic pass over the run corpus or one
//! session's artifacts.
//!
//! Owns the diagnostic session's transcript and project root for the life of
//! the process. The pass is read-only: it inspects the run artifacts through
//! the script tools and hands back Markdown, never editing the repository.

use crate::Config;
use crate::api::Message;
use crate::git::GitFailure;
use crate::prompts;
use crate::tools::{Phase, Source};
use std::path::{Path, PathBuf};

use super::FailureKind;
use super::InvocationContext;
use super::agent::{self, Stop};

/// Why one diagnostic `ask` returned.
///
/// The diagnostic pass offers no control tool, so it can never hand off a
/// summary, plan, specification, ticket set, review, triage report or
/// completion: a turn either ends on the model's own reply or fails in the
/// shared loop.
pub enum Outcome {
    /// The model stopped calling tools. It may be finished, or it may be
    /// waiting for the user -- the wire cannot tell the two apart.
    TurnEnd,
    /// The loop broke off on an error or the step limit; the detail is already
    /// on screen.
    Failed(FailureKind),
}

/// One diagnostic session anchored at a project root.
///
/// The configuration, root and transcript are consumed by the read-only
/// diagnostic turns.
#[allow(dead_code)]
pub struct Session {
    config: Config,
    root: PathBuf,
    messages: Vec<Message>,
}

#[allow(dead_code)]
impl Session {
    /// Open a diagnostic session at `root`: a dirty working tree is allowed,
    /// but the root must be a readable Git repository, checked by the same
    /// crate-private preflight a resuming pipeline session uses.
    pub(crate) fn open(config: &Config, root: &Path, scope: &str) -> Result<Session, GitFailure> {
        crate::git::preflight_repository(root)?;
        Ok(Session::seeded(config, root, scope))
    }

    /// Open a diagnostic session at `root` through the crate's public
    /// boundary: the same repository preflight and the same seeded transcript
    /// as the crate-private opener, with the staged Git failure reduced to its
    /// human-readable reason so no caller outside the crate ever names the
    /// private Git module or its failure type.
    pub fn open_session(config: &Config, root: &Path, scope: &str) -> Result<Session, String> {
        Session::open(config, root, scope).map_err(|failure| failure.reason)
    }

    /// Test-only: build the same seeded session without running any Git
    /// subprocess, so a test can exercise the transcript on a non-repository
    /// root.
    #[cfg(test)]
    pub(crate) fn for_test(config: &Config, root: &Path, scope: &str) -> Session {
        Session::seeded(config, root, scope)
    }

    /// The one seeded transcript: the diagnostic system prompt followed
    /// immediately by the scope, and no user message before the first kickoff.
    fn seeded(config: &Config, root: &Path, scope: &str) -> Session {
        Session {
            config: config.clone(),
            root: root.to_path_buf(),
            messages: vec![Message::system(format!(
                "{}{}{}",
                prompts::DIAGNOSE_SYSTEM_PROMPT,
                scope,
                prompts::decision_guidance(Phase::Diagnose, config.has_jeff())
            ))],
        }
    }

    /// Append one user line to the transcript and run the read-only tool loop
    /// to a stop.
    ///
    /// Every earlier message's reasoning is cleared before the new user message
    /// is appended: diagnostic reasoning belongs to the turn that produced it,
    /// never to the next user-message boundary. The invocation is anchored at
    /// the session root with no session directory, so the sandbox reads the
    /// project while nothing writes a trajectory.
    pub fn ask(&mut self, input: &str) -> Outcome {
        self.clear_reasoning();
        self.messages.push(Message::user(input));
        match agent::run_agent_loop_with_context(
            &mut self.messages,
            &self.config,
            Phase::Diagnose,
            Source::None,
            InvocationContext {
                root: Some(&self.root),
                session_dir: None,
                ticket_id: None,
                attempt: None,
            },
        ) {
            Stop::TurnEnd => Outcome::TurnEnd,
            Stop::Failed(kind) => Outcome::Failed(kind),
            // The diagnostic pass offers no control tool, so no handoff,
            // summary, specification, tickets, review, triage or completion
            // can end one of its turns.
            Stop::Summary(_) => unreachable!("the diagnostic pass offers no summary"),
            Stop::Handoff(_) => unreachable!("the diagnostic pass offers no plan handoff"),
            Stop::Spec(_) => unreachable!("the diagnostic pass offers no specification handoff"),
            Stop::Tickets(_) => unreachable!("the diagnostic pass offers no ticket handoff"),
            Stop::Review(_) => unreachable!("the diagnostic pass offers no review handoff"),
            Stop::Triage(_) => unreachable!("the diagnostic pass offers no triage handoff"),
            Stop::Complete => unreachable!("the diagnostic pass offers no completion"),
        }
    }

    /// Clear every earlier message's reasoning at the next user boundary.
    fn clear_reasoning(&mut self) {
        for message in &mut self.messages {
            message.reasoning_content = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CallError, FunctionCall, Outgoing, RawResponse, Role, ToolCall, Transport};
    use crate::loops::test_support::JEFF_GUIDANCE;
    use crate::prompts::DIAGNOSE_SYSTEM_PROMPT;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A fresh temporary directory removed when the test that owns it ends.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> ScratchDir {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "ejaj-diagnose-test-{}-{id}-{label}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("the scratch directory is creatable");
            ScratchDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Run one Git command in `dir`, failing the test if it does not exit 0.
    fn run_git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "ejaj tests")
            .env("GIT_AUTHOR_EMAIL", "ejaj@example.com")
            .env("GIT_COMMITTER_NAME", "ejaj tests")
            .env("GIT_COMMITTER_EMAIL", "ejaj@example.com")
            .output()
            .expect("git is installed and runs");
        assert!(
            output.status.success(),
            "`git {}` failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Every path under `root`, relative and sorted, for a before/after
    /// comparison that notices any file a session created.
    fn snapshot_tree(root: &Path) -> Vec<String> {
        fn visit(base: &Path, dir: &Path, paths: &mut Vec<String>) {
            let mut entries: Vec<PathBuf> = fs::read_dir(dir)
                .expect("the scratch directory is readable")
                .map(|entry| entry.expect("every directory entry is readable").path())
                .collect();
            entries.sort();
            for path in entries {
                let relative = path
                    .strip_prefix(base)
                    .expect("every entry is under the snapshot root")
                    .to_string_lossy()
                    .replace('\\', "/");
                paths.push(relative);
                if path.is_dir() {
                    visit(base, &path, paths);
                }
            }
        }

        let mut paths = Vec::new();
        visit(root, root, &mut paths);
        paths.sort();
        paths
    }

    /// The repository's working-tree state, exactly as `git status` reports it.
    fn working_tree_state(root: &Path) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args(["status", "--porcelain"])
            .output()
            .expect("git is installed and runs");
        assert!(
            output.status.success(),
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Whether a relative path names a persisted diagnostic trajectory.
    fn is_diagnostic_trajectory(relative: &str) -> bool {
        let name = relative.rsplit('/').next().unwrap_or(relative);
        name == "diagnose.traj.json"
            || (name.starts_with("diagnose-") && name.ends_with(".traj.json"))
    }

    /// A real Git repository with one commit, so the clean and dirty rows
    /// differ by a deliberate change rather than by an unborn branch.
    fn git_repository(root: &Path) {
        run_git(root, &["init", "--quiet"]);
        fs::write(root.join("tracked.txt"), "baseline\n").expect("the tracked file is writable");
        run_git(root, &["add", "--all"]);
        run_git(root, &["commit", "--quiet", "--message", "baseline"]);
    }

    fn config() -> Config {
        Config::new(
            "http://diagnose.test/v1/chat/completions",
            "test-model",
            Some("test-key".to_string()),
        )
    }

    /// The seeded history is exactly one system message and no user message.
    fn assert_single_system_message(session: &Session, expected: &str) {
        assert_eq!(
            session.messages.len(),
            1,
            "the seeded history is exactly one message"
        );
        let message = &session.messages[0];
        assert_eq!(
            message.role,
            Role::System,
            "the one seeded message is the system message"
        );
        assert_eq!(
            message.content.as_deref(),
            Some(expected),
            "the system message carries the diagnostic prompt followed by the scope"
        );
        assert!(
            !session
                .messages
                .iter()
                .any(|message| message.role == Role::User),
            "no user message is seeded before the kickoff turn"
        );
    }

    #[derive(Clone, Copy)]
    enum RootState {
        CleanRepository,
        DirtyRepository,
        NotARepository,
        MissingPath,
    }

    /// Build the scratch root a table row names: a committed repository, that
    /// repository with one untracked change, a plain directory, or a path that
    /// does not exist. The scratch directory is returned with the root so the
    /// caller keeps it alive for the duration of the row.
    fn root_in_state(state: RootState, label: &str) -> (ScratchDir, PathBuf) {
        let scratch = ScratchDir::new(label);
        let root = match state {
            RootState::CleanRepository | RootState::DirtyRepository => {
                git_repository(scratch.path());
                if matches!(state, RootState::DirtyRepository) {
                    fs::write(scratch.path().join("untracked.txt"), "dirty\n")
                        .expect("the dirty file is writable");
                }
                scratch.path().to_path_buf()
            }
            RootState::NotARepository => scratch.path().to_path_buf(),
            RootState::MissingPath => scratch.path().join("missing"),
        };
        (scratch, root)
    }

    #[test]
    fn when_session_is_opened_given_repository_state_then_validates_root() {
        let table = [
            (RootState::CleanRepository, "clean-repository"),
            (RootState::DirtyRepository, "dirty-repository"),
            (RootState::NotARepository, "not-a-repository"),
            (RootState::MissingPath, "missing-path"),
        ];

        for (state, label) in table {
            let (_scratch, root) = root_in_state(state, label);

            let opened = Session::open(&config(), &root, "the run corpus");

            match state {
                RootState::CleanRepository | RootState::DirtyRepository => {
                    assert!(
                        opened.is_ok(),
                        "{label}: a readable Git repository must open even when dirty, got {:?}",
                        opened.err().map(|failure| failure.reason)
                    );
                }
                RootState::NotARepository | RootState::MissingPath => {
                    let failure = opened
                        .err()
                        .expect("a root that is not a readable Git repository must not open");
                    assert_eq!(
                        failure.stage, "preflight",
                        "{label}: the failure is the Git preflight stage"
                    );
                    assert!(
                        !failure.reason.is_empty(),
                        "{label}: the failure carries a diagnostic"
                    );
                }
            }
        }
    }

    #[test]
    fn when_session_is_opened_given_scope_then_seeds_single_system_message() {
        let table = [("the run corpus under .ejaj", false), ("", true)];

        for (scope, bare_prompt) in table {
            let scratch = ScratchDir::new("scope-seeding");
            git_repository(scratch.path());

            let session = match Session::open(&config(), scratch.path(), scope) {
                Ok(session) => session,
                Err(failure) => panic!("a clean Git repository opens: {}", failure.reason),
            };

            let expected = format!("{DIAGNOSE_SYSTEM_PROMPT}{scope}");
            assert_single_system_message(&session, &expected);
            if bare_prompt {
                assert_eq!(
                    session.messages[0].content.as_deref(),
                    Some(DIAGNOSE_SYSTEM_PROMPT),
                    "an empty scope yields the bare diagnostic prompt"
                );
            }
        }
    }

    #[test]
    fn when_opening_diagnose_session_given_clean_repository_then_seeds_system_message() {
        let scratch = ScratchDir::new("open-session-clean");
        git_repository(scratch.path());
        let scope = "# the run corpus under .diagnose";

        let session = Session::open_session(&config(), scratch.path(), scope)
            .expect("a clean Git repository opens through the public wrapper");

        assert_single_system_message(&session, &format!("{DIAGNOSE_SYSTEM_PROMPT}{scope}"));
    }

    #[test]
    fn when_opening_diagnose_session_given_repository_state_then_returns_seeded_session_or_preflight_reason()
     {
        let table = [
            (RootState::CleanRepository, "open-session-clean-repository"),
            (RootState::DirtyRepository, "open-session-dirty-repository"),
            (RootState::NotARepository, "open-session-not-a-repository"),
            (RootState::MissingPath, "open-session-missing-path"),
        ];
        let scope = "# the run corpus state table";

        for (state, label) in table {
            let (_scratch, root) = root_in_state(state, label);

            let opened = Session::open_session(&config(), &root, scope);

            match state {
                RootState::CleanRepository | RootState::DirtyRepository => {
                    let session = opened.unwrap_or_else(|reason| {
                        panic!("{label}: a readable Git repository must open, got {reason}")
                    });
                    assert_single_system_message(
                        &session,
                        &format!("{DIAGNOSE_SYSTEM_PROMPT}{scope}"),
                    );
                }
                RootState::NotARepository | RootState::MissingPath => {
                    let reason = match opened {
                        Ok(_) => panic!(
                            "{label}: a root that is not a readable Git repository must not open"
                        ),
                        Err(reason) => reason,
                    };
                    assert!(!reason.is_empty(), "{label}: the reason is a diagnostic");
                    assert!(
                        reason.contains(&root.display().to_string()),
                        "{label}: the reason names the root it refused: {reason}"
                    );
                    assert!(
                        reason.contains("git status --porcelain --untracked-files=all"),
                        "{label}: the reason names the status read that failed: {reason}"
                    );
                }
            }
        }
    }

    #[test]
    fn when_opening_diagnose_session_given_non_repository_root_then_returns_reason_string() {
        let scratch = ScratchDir::new("open-session-reason-string");
        let root = scratch.path();

        let reason = Session::open_session(&config(), root, "# the run corpus")
            .err()
            .expect("a root that is not a Git repository must not open");

        assert!(!reason.is_empty(), "the wrapper returns a diagnostic");
        assert!(
            !reason.starts_with("preflight"),
            "the wrapper returns the bare reason, not a stage label: {reason}"
        );
        assert!(
            reason.contains(&root.display().to_string()),
            "the reason names the refused root: {reason}"
        );

        let failure = Session::open(&config(), root, "# the run corpus")
            .err()
            .expect("the crate-private opener refuses the same root");
        assert_eq!(
            failure.stage, "preflight",
            "the internal failure keeps its preflight stage"
        );
        assert_eq!(
            reason, failure.reason,
            "the wrapper returns exactly the preflight reason"
        );
    }

    #[test]
    fn when_session_is_built_for_tests_given_non_repository_root_then_succeeds_without_git_subprocess()
     {
        let scratch = ScratchDir::new("for-test-non-repository");
        let root = scratch.path();

        let status = Command::new("git")
            .current_dir(root)
            .args(["status", "--porcelain"])
            .output()
            .expect("git is installed and runs");
        assert!(
            !status.status.success(),
            "the scratch root must not be a Git repository for this test to prove anything"
        );

        let session = Session::for_test(&config(), root, "# run corpus");

        assert_single_system_message(&session, &format!("{DIAGNOSE_SYSTEM_PROMPT}# run corpus"));
    }

    /// A transport that serves canned chat-completions replies in order and
    /// records every request body it saw. It is the only scripted boundary: the
    /// session, the loop and the sandbox are the real production code.
    struct Script {
        replies: Mutex<Vec<Reply>>,
        requests: Mutex<Vec<serde_json::Value>>,
    }

    /// One scripted answer from the transport boundary: a raw HTTP response or
    /// a transport-level failure.
    enum Reply {
        Response(RawResponse),
        Failure(CallError),
    }

    impl Script {
        fn new(bodies: Vec<String>) -> Arc<Script> {
            Script::with_replies(
                bodies
                    .into_iter()
                    .map(|body| Reply::Response(RawResponse { status: 200, body }))
                    .collect(),
            )
        }

        fn with_replies(replies: Vec<Reply>) -> Arc<Script> {
            Arc::new(Script {
                replies: Mutex::new(replies),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<serde_json::Value> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Transport for Script {
        fn send(&self, outgoing: &Outgoing) -> Result<RawResponse, CallError> {
            self.requests.lock().unwrap().push(outgoing.body.clone());
            let mut replies = self.replies.lock().unwrap();
            assert!(
                !replies.is_empty(),
                "the diagnostic pass made an unexpected extra request"
            );
            match replies.remove(0) {
                Reply::Response(response) => Ok(response),
                Reply::Failure(error) => Err(error),
            }
        }
    }

    /// One plain chat-completions reply: the shape a diagnostic turn ends on.
    fn answer(text: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": text,
                    "tool_calls": [],
                }
            }]
        })
        .to_string()
    }

    /// One chat-completions assistant reply: optional text and the given
    /// `(name, arguments)` tool calls.
    fn tool_reply(content: Option<&str>, calls: &[(&str, String)]) -> String {
        let tool_calls: Vec<serde_json::Value> = calls
            .iter()
            .enumerate()
            .map(|(index, (name, arguments))| {
                serde_json::json!({
                    "id": format!("call-{index}"),
                    "type": "function",
                    "function": { "name": name, "arguments": arguments },
                })
            })
            .collect();
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": content,
                    "tool_calls": tool_calls,
                }
            }]
        })
        .to_string()
    }

    fn scripted_config(script: Arc<Script>) -> Config {
        Config::new(
            "http://diagnose.test/v1/chat/completions",
            "test-model",
            Some("test-key".to_string()),
        )
        .with_transport(script)
    }

    /// The transcript exactly as it went on the wire in one recorded request.
    fn recorded_messages(request: &serde_json::Value) -> Vec<Message> {
        serde_json::from_value(request["messages"].clone())
            .expect("the recorded diagnostic transcript decodes")
    }

    /// The tool names one recorded request advertised, in wire order.
    fn advertised_tools(request: &serde_json::Value) -> Vec<String> {
        request["tools"]
            .as_array()
            .expect("the recorded request carries a tools array")
            .iter()
            .map(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .expect("every advertised tool names its function")
                    .to_string()
            })
            .collect()
    }

    /// Core entry-point behavior: a plain-text reply ends the turn, the earlier
    /// assistant reasoning is cleared without touching its other fields, the new
    /// user input is last, and the request advertises the diagnostic phase's
    /// single read-only tool.
    #[test]
    fn when_asking_given_prior_reasoning_and_plain_text_reply_then_clears_reasoning_and_ends_turn()
    {
        let script = Script::new(vec![answer("the diagnostic turn continues")]);
        let config = scripted_config(script.clone());
        let scratch = ScratchDir::new("ask-clears-reasoning");
        let mut session = Session::for_test(&config, scratch.path(), "# scope notice");

        let mut extra = serde_json::Map::new();
        extra.insert("provider_field".to_string(), serde_json::json!("kept"));
        let arguments = serde_json::json!({ "code": "return 1;" }).to_string();
        let earlier = Message {
            role: Role::Assistant,
            content: Some("earlier diagnostic turn".to_string()),
            tool_calls: Some(vec![ToolCall {
                id: "call-1".to_string(),
                kind: "function".to_string(),
                function: FunctionCall {
                    name: "execute_script".to_string(),
                    arguments: arguments.clone(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: Some("private diagnostic reasoning".to_string()),
            extra: extra.clone(),
            usage: None,
            truncated: false,
            commentary: false,
        };
        session.messages.push(earlier.clone());
        session.messages.push(Message::tool("call-1", "1"));

        match session.ask("inspect the failing ticket") {
            Outcome::TurnEnd => {}
            Outcome::Failed(kind) => {
                panic!("a plain-text reply must end the turn, got {kind:?}")
            }
        }

        let requests = script.requests();
        assert_eq!(requests.len(), 1, "one model turn answered the ask");
        assert_eq!(
            advertised_tools(&requests[0]),
            vec!["execute_script".to_string()],
            "the diagnostic request offers only the read-only script tool"
        );

        let sent = recorded_messages(&requests[0]);
        let replayed = sent
            .iter()
            .find(|message| {
                message.role == Role::Assistant
                    && message.content.as_deref() == Some("earlier diagnostic turn")
            })
            .expect("the earlier assistant turn is replayed");
        assert_eq!(
            replayed.reasoning_content, None,
            "prior reasoning belongs to the turn that produced it"
        );
        assert_eq!(replayed.content, earlier.content);
        assert_eq!(replayed.role, earlier.role);
        assert_eq!(replayed.tool_call_id, earlier.tool_call_id);
        assert_eq!(replayed.extra, extra);
        let calls = replayed
            .tool_calls
            .as_ref()
            .expect("the earlier tool call is preserved");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call-1");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "execute_script");
        assert_eq!(calls[0].function.arguments, arguments);

        let last = sent.last().expect("the request carries the new user input");
        assert_eq!(last.role, Role::User);
        assert_eq!(last.content.as_deref(), Some("inspect the failing ticket"));
    }

    /// Core entry-point behavior: a second ask replays the full first turn --
    /// system prompt, first user input and first assistant reply -- in order
    /// before the second user input.
    #[test]
    fn when_asking_again_given_first_turn_completed_then_preserves_full_history() {
        let script = Script::new(vec![
            answer("first diagnostic reply"),
            answer("second diagnostic reply"),
        ]);
        let config = scripted_config(script.clone());
        let scratch = ScratchDir::new("ask-history");
        let mut session = Session::for_test(&config, scratch.path(), "# scope");

        assert!(matches!(
            session.ask("first diagnostic question"),
            Outcome::TurnEnd
        ));
        assert!(matches!(
            session.ask("second diagnostic question"),
            Outcome::TurnEnd
        ));

        let requests = script.requests();
        assert_eq!(requests.len(), 2, "each ask made exactly one request");
        let sent = recorded_messages(&requests[1]);
        assert_eq!(sent.len(), 4, "the second request replays the whole turn");
        let expected_system = format!("{DIAGNOSE_SYSTEM_PROMPT}# scope");
        assert_eq!(sent[0].role, Role::System);
        assert_eq!(sent[0].content.as_deref(), Some(expected_system.as_str()));
        assert_eq!(sent[1].role, Role::User);
        assert_eq!(
            sent[1].content.as_deref(),
            Some("first diagnostic question")
        );
        assert_eq!(sent[2].role, Role::Assistant);
        assert_eq!(sent[2].content.as_deref(), Some("first diagnostic reply"));
        assert_eq!(sent[3].role, Role::User);
        assert_eq!(
            sent[3].content.as_deref(),
            Some("second diagnostic question")
        );
    }

    /// Edge-case table: each scripted provider failure maps to the shared
    /// loop's matching failure kind, and a failed turn never becomes a handoff.
    #[test]
    fn when_asking_given_scripted_provider_failure_then_maps_to_failed_kind() {
        let transport_replies = (0..crate::retry::MAX_ATTEMPTS)
            .map(|_| Reply::Failure(CallError::Transport("connection reset".to_string())))
            .collect();
        let table: Vec<(&str, Vec<Reply>, FailureKind)> = vec![
            ("transport error", transport_replies, FailureKind::Transport),
            (
                "API error",
                vec![Reply::Response(RawResponse {
                    status: 400,
                    body: serde_json::json!({
                        "error": { "message": "the request was rejected" }
                    })
                    .to_string(),
                })],
                FailureKind::Api,
            ),
            (
                "malformed response",
                vec![Reply::Response(RawResponse {
                    status: 200,
                    body: serde_json::json!({ "choices": [] }).to_string(),
                })],
                FailureKind::Malformed,
            ),
        ];

        for (label, replies, expected) in table {
            let script = Script::with_replies(replies);
            let config = scripted_config(script.clone());
            let scratch = ScratchDir::new("ask-failure");
            let mut session = Session::for_test(&config, scratch.path(), "# scope");

            match session.ask("explain the failure") {
                Outcome::TurnEnd => panic!("{label}: a failed turn must not end as a turn"),
                Outcome::Failed(kind) => {
                    assert_eq!(
                        kind, expected,
                        "{label}: the loop's failure kind is preserved"
                    )
                }
            }
            assert!(
                !script.requests().is_empty(),
                "{label}: the scripted boundary was actually consulted"
            );
        }
    }

    /// Core entry-point behavior: a model-issued `execute_script` call with an
    /// explicit `.ejaj/**` glob runs through the real sandbox rooted at the
    /// session root (and with no session directory), and the delivered result --
    /// an artifact listing or an empty list, never an error -- reaches the next
    /// model request.
    #[test]
    fn when_model_calls_script_given_explicit_artifact_glob_then_delivers_result() {
        let table = [
            (
                "an existing artifact",
                Some((".ejaj/run/notes.md", "# diagnostic notes\n")),
                r#"[".ejaj/run/notes.md"]"#,
            ),
            ("an empty artifact directory", None, "[]"),
        ];

        for (label, artifact, expected) in table {
            let scratch = ScratchDir::new("script-artifact-glob");
            git_repository(scratch.path());
            fs::create_dir_all(scratch.path().join(".ejaj/run"))
                .expect("the artifact directory is creatable");
            if let Some((relative, body)) = artifact {
                fs::write(scratch.path().join(relative), body)
                    .expect("the artifact file is writable");
            }

            let arguments =
                serde_json::json!({ "code": r#"return tools.list(".ejaj/**/*.md").sort();"# })
                    .to_string();
            let script = Script::new(vec![
                tool_reply(
                    Some("Inspecting the run artifacts."),
                    &[("execute_script", arguments)],
                ),
                answer("the artifacts are visible"),
            ]);
            let config = scripted_config(script.clone());
            let mut session = Session::for_test(&config, scratch.path(), "# scope");

            match session.ask("list the run artifacts") {
                Outcome::TurnEnd => {}
                Outcome::Failed(kind) => {
                    panic!("{label}: the artifact call must be delivered, got {kind:?}")
                }
            }

            let requests = script.requests();
            assert_eq!(
                requests.len(),
                2,
                "{label}: the tool call is answered by a second model turn"
            );
            let sent = recorded_messages(&requests[1]);
            let tool_result = sent
                .iter()
                .rev()
                .find(|message| message.role == Role::Tool)
                .unwrap_or_else(|| panic!("{label}: the model receives a tool result"));
            assert_eq!(
                tool_result.content.as_deref(),
                Some(expected),
                "{label}: the real sandbox delivers the artifact listing"
            );
        }
    }

    /// Contract and invariant check: completing diagnostic asks is read-only.
    /// The session leaves the working tree and the existing artifacts exactly
    /// as they were, and persists no `trajectories/` directory and no
    /// `diagnose.traj.json` (or numbered variant) anywhere under its root.
    #[test]
    fn when_asks_complete_given_read_only_session_then_persists_no_trajectory_or_new_files() {
        let scratch = ScratchDir::new("read-only-session");
        git_repository(scratch.path());
        fs::create_dir_all(scratch.path().join(".ejaj/run"))
            .expect("the artifact directory is creatable");
        fs::write(
            scratch.path().join(".ejaj/run/existing.md"),
            "# existing diagnostic artifact\n",
        )
        .expect("the baseline artifact is writable");

        let script = Script::new(vec![
            answer("the first diagnostic reply"),
            answer("the second diagnostic reply"),
        ]);
        let config = scripted_config(script.clone());
        let mut session = Session::for_test(&config, scratch.path(), "# scope");

        let files_before = snapshot_tree(scratch.path());
        let tree_before = working_tree_state(scratch.path());

        assert!(matches!(
            session.ask("what does the existing artifact say?"),
            Outcome::TurnEnd
        ));
        assert!(matches!(
            session.ask("continue the diagnosis"),
            Outcome::TurnEnd
        ));

        assert_eq!(
            snapshot_tree(scratch.path()),
            files_before,
            "the read-only session created, removed or rewrote a file"
        );
        assert_eq!(
            working_tree_state(scratch.path()),
            tree_before,
            "the read-only session changed the working tree"
        );
        assert!(
            !scratch.path().join("trajectories").exists(),
            "the session root gained a trajectories directory"
        );
        let persisted: Vec<String> = snapshot_tree(scratch.path())
            .into_iter()
            .filter(|relative| is_diagnostic_trajectory(relative))
            .collect();
        assert!(
            persisted.is_empty(),
            "the read-only session persisted a diagnostic trajectory: {persisted:?}"
        );
    }

    /// Regression: the seeded transcript stays exactly one system message, and
    /// with Jeff configured that message is the diagnose prompt, then the
    /// scope, then the diagnose phase's guidance, in that order.
    #[test]
    fn when_diagnose_session_seeded_given_jeff_configured_then_single_system_message_matches_prompt_scope_guidance_shape()
     {
        let scratch = ScratchDir::new("seeded-jeff");
        let config = config().with_jeff(
            "http://jeff.test/v1/chat/completions",
            "jeff-model",
            Some("jeff-key".to_string()),
        );
        let scope = "# the run corpus under .ejaj";

        let session = Session::for_test(&config, scratch.path(), scope);

        assert_single_system_message(
            &session,
            &format!("{DIAGNOSE_SYSTEM_PROMPT}{scope}{JEFF_GUIDANCE}"),
        );
    }

    /// Empty/zero/nil boundary: without Jeff configured the appended guidance is
    /// empty, so the seeded system message is exactly the prompt followed by the
    /// scope, byte for byte.
    #[test]
    fn when_session_started_given_jeff_not_configured_then_first_message_is_byte_identical_to_before()
     {
        let scratch = ScratchDir::new("seeded-without-jeff");
        let config = config();
        let scope = "# the run corpus under .ejaj";

        let session = Session::for_test(&config, scratch.path(), scope);

        assert_single_system_message(&session, &format!("{DIAGNOSE_SYSTEM_PROMPT}{scope}"));
    }
}
