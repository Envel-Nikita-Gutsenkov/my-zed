use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use anyhow::Result;
use futures::AsyncReadExt as _;
use gpui::{App, AppContext as _, Entity, SharedString, Task};
use language_model::LanguageModelToolResultContent;
use parking_lot::Mutex;
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use std::collections::{BTreeSet, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use crate::{AgentTool, ToolCallEventStream, ToolInput};

const DEFAULT_MAX_TIMEOUT_SECS: u64 = 900;
const MAX_OUTPUT_CHARS: usize = 32_000;

static CLI_MODELS_CACHE: LazyLock<Mutex<HashMap<String, Vec<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static CLI_MODELS_ATTEMPTED: LazyLock<Mutex<BTreeSet<String>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));

/// Well-known external agent CLIs that can be auto-detected on PATH or in standard user bin directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedExternalCli {
    pub id: &'static str,
    pub display_name: &'static str,
    pub command: String,
    pub available: bool,
    pub resolved_path: Option<PathBuf>,
}

const KNOWN_EXTERNAL_CLIS: &[(&str, &str, &[&str])] = &[
    ("agy", "Antigravity CLI (agy)", &["agy"]),
    ("opencode", "OpenCode CLI (opencode)", &["opencode"]),
    (
        "commandcode",
        "Command Code CLI (commandcode)",
        &["commandcode", "command-code"],
    ),
    ("claude", "Claude Code CLI (claude)", &["claude"]),
    ("codex", "Codex CLI (codex)", &["codex"]),
    ("gemini", "Gemini CLI (gemini)", &["gemini"]),
];

fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".npm-global/bin"));
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join("bin"));
    }
    dirs
}

/// Resolves a CLI command name or path, checking `PATH` and common user bin directories.
pub fn resolve_cli_executable(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let as_path = Path::new(trimmed);
    if as_path.is_absolute() || trimmed.contains(std::path::MAIN_SEPARATOR) {
        return as_path.is_file().then(|| as_path.to_path_buf());
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(trimmed);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for dir in extra_bin_dirs() {
        let candidate = dir.join(trimmed);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Detects installed external agent CLIs on the current machine.
pub fn detect_installed_clis() -> Vec<DetectedExternalCli> {
    KNOWN_EXTERNAL_CLIS
        .iter()
        .map(|(id, display_name, aliases)| {
            let resolved = aliases
                .iter()
                .find_map(|alias| resolve_cli_executable(alias).map(|path| (*alias, path)));
            match resolved {
                Some((alias, path)) => DetectedExternalCli {
                    id,
                    display_name,
                    command: alias.to_string(),
                    available: true,
                    resolved_path: Some(path),
                },
                None => DetectedExternalCli {
                    id,
                    display_name,
                    command: (*id).to_string(),
                    available: false,
                    resolved_path: None,
                },
            }
        })
        .collect()
}

/// Returns cached models for a CLI command, if previously fetched.
pub fn cached_cli_models(cli_command: &str) -> Vec<String> {
    let key = cli_binary_name(cli_command);
    CLI_MODELS_CACHE
        .lock()
        .get(&key)
        .cloned()
        .unwrap_or_default()
}

/// Returns whether model discovery has already been attempted for this CLI.
pub fn has_attempted_cli_models(cli_command: &str) -> bool {
    let key = cli_binary_name(cli_command);
    CLI_MODELS_ATTEMPTED.lock().contains(&key)
}

/// Queries the given CLI for its available models (e.g. `agy models`, `opencode models`),
/// caches the result, and returns the discovered model IDs.
///
/// Blocks until the CLI answers, so every caller invokes it from a background task;
/// that is why the std command (with a polling timeout) is used here.
#[allow(clippy::disallowed_methods)]
pub fn refresh_cli_models(cli_command: &str) -> Vec<String> {
    let binary = cli_binary_name(cli_command);
    CLI_MODELS_ATTEMPTED.lock().insert(binary.clone());
    let Some(executable) = resolve_cli_executable(cli_command) else {
        return Vec::new();
    };

    let args: &[&str] = match binary.as_str() {
        "agy" | "opencode" => &["models"],
        // `commandcode --list-models` prints the whole catalogue, grouped by
        // vendor. Without it the supervisor model menu stayed empty on a
        // machine whose only installed CLI was Command Code.
        "commandcode" | "command-code" => &["--list-models"],
        _ => return Vec::new(),
    };
    let grouped = matches!(binary.as_str(), "commandcode" | "command-code");

    let mut cmd = util::command::new_std_command(&executable);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let Ok(mut child) = cmd.spawn() else {
        return Vec::new();
    };

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    if let Err(error) = child.kill() {
                        log::debug!("failed to kill model discovery CLI: {error}");
                    }
                    if let Err(error) = child.wait() {
                        log::debug!("failed to reap model discovery CLI: {error}");
                    }
                    return Vec::new();
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                log::debug!("failed to poll model discovery CLI: {error}");
                return Vec::new();
            }
        }
    }

    let mut stdout_buf = Vec::new();
    if let Some(mut stdout) = child.stdout.take()
        && let Err(error) = stdout.read_to_end(&mut stdout_buf)
    {
        log::debug!("failed to read model discovery output: {error}");
    }
    let stdout = String::from_utf8_lossy(&stdout_buf);
    let models = if grouped {
        parse_grouped_models_list(&stdout)
    } else {
        parse_models_list(&stdout)
    };
    if !models.is_empty() {
        CLI_MODELS_CACHE.lock().insert(binary, models.clone());
    }
    models
}

fn parse_models_list(stdout: &str) -> Vec<String> {
    collect_models(stdout.lines(), false)
}

/// Parses a catalogue that groups models under vendor headings, as
/// `commandcode --list-models` does: headings such as `Open Source` or
/// `Anthropic`, each followed by `<model_id>   <description>` entries.
///
/// A heading has no separator character in its first word, while every model id
/// in this format has at least one, which keeps headings out of the list.
fn parse_grouped_models_list(stdout: &str) -> Vec<String> {
    collect_models(stdout.lines(), true)
}

fn collect_models<'a>(
    lines: impl Iterator<Item = &'a str>,
    require_separator: bool,
) -> Vec<String> {
    let mut models = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Fetching")
            || trimmed.starts_with("ERROR")
            || trimmed.starts_with("WARN")
            || trimmed.starts_with("INFO")
            || trimmed.starts_with("Available")
            || trimmed.starts_with("Usage")
            || trimmed.starts_with('#')
        {
            continue;
        }
        // `agy models` prints `<model_id>\t<Display Name>`, while `opencode models` prints `<model_id>`.
        let Some(model_id) = trimmed
            .split(['\t', ' '])
            .next()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !model_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
        {
            continue;
        }
        if require_separator && !model_id.contains(['-', '_', '.', '/', ':']) {
            continue;
        }
        if !models.iter().any(|existing| existing == model_id) {
            models.push(model_id.to_string());
        }
    }
    models
}

fn cli_binary_name(cli_command: &str) -> String {
    Path::new(cli_command.trim())
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(cli_command.trim())
        .to_string()
}

/// Shared per-thread runtime state for Supervisor external-agent delegation.
#[derive(Debug, Default)]
pub struct SupervisorRuntimeState {
    pub cli_override: Option<String>,
    pub model_override: Option<String>,
    pub cooldowns: HashMap<String, (Instant, String)>,
}

impl SupervisorRuntimeState {
    /// Returns remaining cooldown seconds if the given CLI is currently in rate-limit cooldown.
    pub fn active_cooldown(&mut self, cli_command: &str, now: Instant) -> Option<(u64, String)> {
        let key = cli_binary_name(cli_command);
        let (until, reason) = self.cooldowns.get(&key)?.clone();
        if now < until {
            let remaining = (until - now).as_secs().max(1);
            Some((remaining, reason))
        } else {
            self.cooldowns.remove(&key);
            None
        }
    }

    pub fn record_rate_limit(
        &mut self,
        cli_command: &str,
        now: Instant,
        cooldown_secs: u64,
        reason: String,
    ) {
        let key = cli_binary_name(cli_command);
        self.cooldowns.insert(
            key,
            (now + Duration::from_secs(cooldown_secs.max(10)), reason),
        );
    }
}

/// Kind of task delegated to the external agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExternalTaskKind {
    /// Read-only investigation, codebase exploration, or root-cause analysis (runs in `plan` mode when supported).
    Investigate,
    /// Diagnose and fix a bug or failing test.
    Fix,
    /// Implement a new feature, refactor, or write code/tests.
    Implement,
    /// Review changes, diffs, or architecture.
    Review,
}

impl ExternalTaskKind {
    fn cli_mode(self) -> &'static str {
        match self {
            // `agy` cannot execute tools in plan mode when run headless (`--print`), so
            // investigate/review would come back empty. Use `auto` (which executes) and
            // enforce read-only behavior via a prompt directive instead.
            Self::Investigate | Self::Review | Self::Fix | Self::Implement => "auto",
        }
    }

    fn read_only(self) -> bool {
        matches!(self, Self::Investigate | Self::Review)
    }
}

/// Delegate a task to the configured external CLI agent (such as Antigravity CLI `agy`)
/// while acting as a Supervisor.
///
/// ### When to use
/// - Only available when Supervisor mode is enabled for this chat.
/// - Use this to delegate tasks like `investigate`, `fix`, `implement`, or `review`
///   to the external agent, even before you have fully explored the problem yourself.
/// - Reuse `session_id` to send follow-up instructions to the same external session.
///
/// ### Supervisor verification & quota rules
/// - Always verify the external agent's work! Check `changed_files` and `git_diff_stat`
///   returned by this tool, inspect modified files with `read_file`, and run diagnostics
///   or tests before accepting the result.
/// - If this tool returns `status: "rate_limited"`, `status: "auth_error"`,
///   `status: "timeout"`, or `status: "unavailable"`, do NOT retry in a loop.
///   Immediately fall back to completing the task yourself with your own native tools.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub struct DelegateExternalAgentInput {
    /// Short label shown in the UI while the external agent runs (e.g., "Delegating fix to agy").
    pub label: String,
    /// Kind of task being delegated: `investigate`, `fix`, `implement`, or `review`.
    pub task_kind: ExternalTaskKind,
    /// Self-contained prompt for the external agent, including goals, file paths, and constraints.
    pub prompt: String,
    /// Optional external session/conversation ID to continue an earlier external run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional model override for this call. Omit to use the configured Supervisor model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional timeout in seconds for this call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentStatus {
    Success,
    RateLimited,
    AuthError,
    Timeout,
    Unavailable,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DelegateExternalAgentOutput {
    pub status: ExternalAgentStatus,
    pub cli_command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_diff_stat: Option<String>,
    pub output: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempted_clis: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_guidance: Option<String>,
}

impl From<DelegateExternalAgentOutput> for LanguageModelToolResultContent {
    fn from(output: DelegateExternalAgentOutput) -> Self {
        serde_json::to_string(&output)
            .unwrap_or_else(|error| {
                format!("Failed to serialize delegate_external_agent output: {error}")
            })
            .into()
    }
}

pub struct DelegateExternalAgentTool {
    project: Entity<Project>,
    runtime_state: Arc<Mutex<SupervisorRuntimeState>>,
}

impl DelegateExternalAgentTool {
    pub fn new(
        project: Entity<Project>,
        runtime_state: Arc<Mutex<SupervisorRuntimeState>>,
    ) -> Self {
        Self {
            project,
            runtime_state,
        }
    }
}

impl AgentTool for DelegateExternalAgentTool {
    type Input = DelegateExternalAgentInput;
    type Output = DelegateExternalAgentOutput;

    const NAME: &'static str = "delegate_external_agent";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Execute
    }

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => SharedString::from(input.label),
            Err(_) => "Delegate to external agent".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        _event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        let supervisor_settings = AgentSettings::get_global(cx).supervisor.clone();
        let project = self.project.clone();
        let runtime_state = self.runtime_state.clone();

        let working_dir = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf());

        let background_executor = cx.background_executor().clone();

        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|error| DelegateExternalAgentOutput {
                status: ExternalAgentStatus::Error,
                cli_command: supervisor_settings.cli_command.clone(),
                model: None,
                session_id: None,
                exit_code: None,
                retry_after_secs: None,
                changed_files: Vec::new(),
                git_diff_stat: None,
                output: format!("Invalid tool input: {error}"),
                attempted_clis: Vec::new(),
                fallback_guidance: Some(
                    "Fix the tool arguments or complete the task with native tools.".to_string(),
                ),
            })?;

            let primary_cli = runtime_state
                .lock()
                .cli_override
                .clone()
                .unwrap_or_else(|| supervisor_settings.cli_command.clone());

            let model = input
                .model
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| runtime_state.lock().model_override.clone())
                .or_else(|| supervisor_settings.model.clone());

            let Some(work_dir) = working_dir else {
                return Err(DelegateExternalAgentOutput {
                    status: ExternalAgentStatus::Unavailable,
                    cli_command: primary_cli,
                    model,
                    session_id: input.session_id,
                    exit_code: None,
                    retry_after_secs: None,
                    changed_files: Vec::new(),
                    git_diff_stat: None,
                    output: "No project worktree is open to run the external agent in.".to_string(),
                    attempted_clis: Vec::new(),
                    fallback_guidance: Some(
                        "Complete the task using native tools.".to_string(),
                    ),
                });
            };

            let mut candidates = vec![primary_cli.clone()];
            if supervisor_settings.auto_fallback {
                for fallback in &supervisor_settings.fallback_clis {
                    let trimmed = fallback.trim();
                    if !trimmed.is_empty()
                        && !candidates
                            .iter()
                            .any(|existing| cli_binary_name(existing) == cli_binary_name(trimmed))
                    {
                        candidates.push(trimmed.to_string());
                    }
                }
            }

            let timeout_secs = input
                .timeout_secs
                .unwrap_or(supervisor_settings.timeout_secs)
                .clamp(10, DEFAULT_MAX_TIMEOUT_SECS);
            let cooldown_secs = supervisor_settings.rate_limit_cooldown_secs;
            let effort = supervisor_settings.effort.clone();

            let mut attempted_clis = Vec::new();
            let mut last_failure: Option<DelegateExternalAgentOutput> = None;

            for (index, candidate_cli) in candidates.iter().enumerate() {
                if let Some((remaining_secs, reason)) = runtime_state
                    .lock()
                    .active_cooldown(candidate_cli, Instant::now())
                {
                    attempted_clis.push(format!("{candidate_cli} (cooldown {remaining_secs}s)"));
                    last_failure = Some(DelegateExternalAgentOutput {
                        status: ExternalAgentStatus::RateLimited,
                        cli_command: candidate_cli.clone(),
                        model: model.clone(),
                        session_id: input.session_id.clone(),
                        exit_code: None,
                        retry_after_secs: Some(remaining_secs),
                        changed_files: Vec::new(),
                        git_diff_stat: None,
                        output: format!(
                            "External agent '{candidate_cli}' is in rate-limit cooldown ({remaining_secs}s remaining): {reason}"
                        ),
                        attempted_clis: attempted_clis.clone(),
                        fallback_guidance: Some(
                            "Do not retry the rate-limited CLI during cooldown. Complete the task yourself using native tools."
                                .to_string(),
                        ),
                    });
                    continue;
                }

                // Only pass the configured model override to the primary CLI; fallback CLIs use their own authorized default model.
                let candidate_model = if index == 0 { model.clone() } else { None };
                let cli_to_run = resolve_cli_executable(candidate_cli)
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_else(|| candidate_cli.clone());
                let input_for_run = input.clone();
                let work_dir_for_run = work_dir.clone();
                let effort_for_run = if index == 0 { effort.clone() } else { None };
                let bg_for_run = background_executor.clone();

                let result = cx
                    .background_spawn(async move {
                        run_external_cli(
                            &cli_to_run,
                            &work_dir_for_run,
                            &input_for_run,
                            candidate_model.as_deref(),
                            effort_for_run.as_deref(),
                            timeout_secs,
                            &bg_for_run,
                        )
                        .await
                    })
                    .await;

                match result {
                    Ok(mut output) => match output.status {
                        ExternalAgentStatus::Success => {
                            attempted_clis.push(candidate_cli.clone());
                            output.attempted_clis = attempted_clis;
                            return Ok(output);
                        }
                        ExternalAgentStatus::RateLimited => {
                            runtime_state.lock().record_rate_limit(
                                candidate_cli,
                                Instant::now(),
                                cooldown_secs,
                                output.output.clone(),
                            );
                            attempted_clis.push(format!("{candidate_cli} (rate_limited)"));
                            output.attempted_clis = attempted_clis.clone();
                            last_failure = Some(output);
                        }
                        ExternalAgentStatus::AuthError | ExternalAgentStatus::Unavailable => {
                            attempted_clis.push(format!("{candidate_cli} ({:?})", output.status));
                            output.attempted_clis = attempted_clis.clone();
                            last_failure = Some(output);
                        }
                        _ => {
                            attempted_clis.push(candidate_cli.clone());
                            output.attempted_clis = attempted_clis;
                            return Err(output);
                        }
                    },
                    Err(mut error_output) => {
                        let can_fallback = matches!(
                            error_output.status,
                            ExternalAgentStatus::Unavailable
                                | ExternalAgentStatus::RateLimited
                                | ExternalAgentStatus::AuthError
                        );
                        attempted_clis.push(format!("{candidate_cli} ({:?})", error_output.status));
                        error_output.attempted_clis = attempted_clis.clone();
                        if can_fallback {
                            last_failure = Some(error_output);
                        } else {
                            return Err(error_output);
                        }
                    }
                }
            }

            Err(last_failure.unwrap_or_else(|| DelegateExternalAgentOutput {
                status: ExternalAgentStatus::Unavailable,
                cli_command: primary_cli,
                model,
                session_id: input.session_id,
                exit_code: None,
                retry_after_secs: None,
                changed_files: Vec::new(),
                git_diff_stat: None,
                output: "All configured external CLIs are unavailable or in cooldown.".to_string(),
                attempted_clis,
                fallback_guidance: Some(
                    "Complete the task yourself using your own native tools.".to_string(),
                ),
            }))
        })
    }
}

// This runs on the background executor, so a blocking child process is fine.
#[allow(clippy::disallowed_methods, clippy::result_large_err)]
async fn run_external_cli(
    cli_command: &str,
    work_dir: &Path,
    input: &DelegateExternalAgentInput,
    model: Option<&str>,
    effort: Option<&str>,
    timeout_secs: u64,
    background_executor: &gpui::BackgroundExecutor,
) -> Result<DelegateExternalAgentOutput, DelegateExternalAgentOutput> {
    let before_status = capture_git_status(work_dir).await;
    let args = build_cli_args(
        cli_command,
        input.task_kind,
        &input.prompt,
        model,
        effort,
        input.session_id.as_deref(),
        timeout_secs,
    );

    let mut command = util::command::new_command(cli_command);
    command
        .args(&args)
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().map_err(|error| {
        let is_not_found = error.kind() == std::io::ErrorKind::NotFound;
        DelegateExternalAgentOutput {
            status: if is_not_found {
                ExternalAgentStatus::Unavailable
            } else {
                ExternalAgentStatus::Error
            },
            cli_command: cli_command.to_string(),
            model: model.map(str::to_string),
            session_id: input.session_id.clone(),
            exit_code: None,
            retry_after_secs: None,
            changed_files: Vec::new(),
            git_diff_stat: None,
            output: if is_not_found {
                format!("External CLI '{cli_command}' was not found on PATH.")
            } else {
                format!("Failed to start '{cli_command}': {error}")
            },
            attempted_clis: Vec::new(),
            fallback_guidance: Some(
                "External CLI could not be started. Proceed with your own native tools."
                    .to_string(),
            ),
        }
    })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_task = background_executor.spawn(async move {
        let mut buffer = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            pipe.read_to_end(&mut buffer).await?;
        }
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&buffer).into_owned())
    });
    let stderr_task = background_executor.spawn(async move {
        let mut buffer = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            pipe.read_to_end(&mut buffer).await?;
        }
        Ok::<_, std::io::Error>(String::from_utf8_lossy(&buffer).into_owned())
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs + 5);
    let mut timed_out = false;
    let exit_status = loop {
        match child.try_status() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    if let Err(error) = child.kill() {
                        log::debug!("external CLI: failed to kill timed out process: {error}");
                    }
                    break child.status().await;
                }
                background_executor.timer(Duration::from_millis(100)).await;
            }
            Err(error) => break Err(error),
        }
    };

    let stdout = match stdout_task.await {
        Ok(text) => text,
        Err(error) => {
            log::debug!("external CLI: failed to read stdout: {error}");
            String::new()
        }
    };
    let stderr = match stderr_task.await {
        Ok(text) => text,
        Err(error) => {
            log::debug!("external CLI: failed to read stderr: {error}");
            String::new()
        }
    };

    if timed_out {
        let after_status = capture_git_status(work_dir).await;
        let changed_files = compute_changed_files(&before_status, &after_status);
        let git_diff_stat = capture_git_diff_stat(work_dir).await;
        return Err(DelegateExternalAgentOutput {
            status: ExternalAgentStatus::Timeout,
            cli_command: cli_command.to_string(),
            model: model.map(str::to_string),
            session_id: input.session_id.clone(),
            exit_code: None,
            retry_after_secs: None,
            changed_files,
            git_diff_stat,
            output: format!("External CLI '{cli_command}' timed out after {timeout_secs}s."),
            attempted_clis: Vec::new(),
            fallback_guidance: Some(
                "Inspect any partially changed files above and continue the task yourself."
                    .to_string(),
            ),
        });
    }

    let after_status = capture_git_status(work_dir).await;
    let changed_files = compute_changed_files(&before_status, &after_status);
    let git_diff_stat = capture_git_diff_stat(work_dir).await;

    let exit_code = exit_status.as_ref().ok().and_then(|status| status.code());
    let succeeded = exit_status.is_ok_and(|status| status.success());
    let parsed = parse_cli_output(&stdout);

    if succeeded {
        let output_text = truncate_output(&parsed.text_or_fallback(&stdout, &stderr));
        return Ok(DelegateExternalAgentOutput {
            status: ExternalAgentStatus::Success,
            cli_command: cli_command.to_string(),
            model: model.map(str::to_string),
            session_id: parsed.session_id.or_else(|| input.session_id.clone()),
            exit_code,
            retry_after_secs: None,
            changed_files,
            git_diff_stat,
            output: output_text,
            attempted_clis: Vec::new(),
            fallback_guidance: None,
        });
    }

    let combined_error = format!(
        "{}\n{}",
        parsed.error.as_deref().unwrap_or(""),
        if stderr.trim().is_empty() {
            stdout.as_str()
        } else {
            stderr.as_str()
        }
    );
    let classified = classify_cli_error(&combined_error);
    let fallback_guidance = match classified {
        ExternalAgentStatus::RateLimited => Some(
            "External agent hit a rate limit or quota. Do NOT retry; complete the task yourself using native tools."
                .to_string(),
        ),
        ExternalAgentStatus::AuthError => Some(
            "External agent is not authenticated or lacks permission. Ask the user to check CLI login or complete the task yourself."
                .to_string(),
        ),
        _ => Some(
            "External agent failed. Inspect any changed files and either adjust your approach or complete the task yourself."
                .to_string(),
        ),
    };

    Ok(DelegateExternalAgentOutput {
        status: classified,
        cli_command: cli_command.to_string(),
        model: model.map(str::to_string),
        session_id: parsed.session_id.or_else(|| input.session_id.clone()),
        exit_code,
        retry_after_secs: None,
        changed_files,
        git_diff_stat,
        output: truncate_output(&combined_error.trim()),
        attempted_clis: Vec::new(),
        fallback_guidance,
    })
}

pub fn build_cli_args(
    cli_command: &str,
    task_kind: ExternalTaskKind,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    session_id: Option<&str>,
    timeout_secs: u64,
) -> Vec<String> {
    let binary_name = cli_binary_name(cli_command);

    let mut args = Vec::new();
    match binary_name.as_str() {
        "agy" => {
            args.push("--output-format".to_string());
            args.push("json".to_string());
            args.push("--mode".to_string());
            args.push(task_kind.cli_mode().to_string());
            args.push("--print-timeout".to_string());
            args.push(format!("{timeout_secs}s"));
            if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(effort) = effort.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--effort".to_string());
                args.push(effort.to_string());
            }
            if let Some(session_id) = session_id.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--conversation".to_string());
                args.push(session_id.to_string());
            }
            let prompt = if task_kind.read_only() {
                format!(
                    "This is a read-only {} task. Do not create, modify, or delete files and do not run mutating commands. Only inspect and report your findings.\n\n{prompt}",
                    match task_kind {
                        ExternalTaskKind::Investigate => "investigation",
                        ExternalTaskKind::Review => "review",
                        _ => unreachable!(),
                    }
                )
            } else {
                prompt.to_string()
            };
            args.push(format!("--print={prompt}"));
        }
        "opencode" => {
            args.push("run".to_string());
            args.push("--format".to_string());
            args.push("json".to_string());
            if matches!(
                task_kind,
                ExternalTaskKind::Investigate | ExternalTaskKind::Review
            ) {
                args.push("--agent".to_string());
                args.push("plan".to_string());
            }
            if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(effort) = effort.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--variant".to_string());
                args.push(effort.to_string());
            }
            if let Some(session_id) = session_id.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--session".to_string());
                args.push(session_id.to_string());
            }
            args.push(prompt.to_string());
        }
        "claude" => {
            args.push("-p".to_string());
            args.push(prompt.to_string());
            args.push("--output-format".to_string());
            args.push("json".to_string());
            if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            if let Some(session_id) = session_id.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--resume".to_string());
                args.push(session_id.to_string());
            }
        }
        _ => {
            args.push("-p".to_string());
            if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
                args.push("--model".to_string());
                args.push(model.to_string());
            }
            args.push(prompt.to_string());
        }
    }
    args
}

#[derive(Debug, Default)]
pub struct ParsedCliOutput {
    pub text: Option<String>,
    pub session_id: Option<String>,
    pub error: Option<String>,
    pub denied_actions: Vec<String>,
}

impl ParsedCliOutput {
    fn text_or_fallback(&self, stdout: &str, stderr: &str) -> String {
        if let Some(text) = &self.text
            && !text.trim().is_empty()
        {
            return text.clone();
        }
        if !self.denied_actions.is_empty() {
            return format!(
                "External agent completed without a response. It was blocked from using: {}.",
                self.denied_actions.join(", ")
            );
        }
        if !stdout.trim().is_empty() {
            // Avoid dumping a raw JSON envelope that carried no textual payload.
            if serde_json::from_str::<serde_json::Value>(stdout.trim()).is_ok() {
                return "External agent completed without returning a textual response."
                    .to_string();
            }
            return stdout.trim().to_string();
        }
        stderr.trim().to_string()
    }
}

pub fn parse_cli_output(stdout: &str) -> ParsedCliOutput {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return ParsedCliOutput::default();
    }

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return extract_from_json_value(&value);
    }

    // Fallback for NDJSON / stream-json: inspect lines from the end.
    let mut parsed = ParsedCliOutput::default();
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            let line_parsed = extract_from_json_value(&value);
            if parsed.session_id.is_none() {
                parsed.session_id = line_parsed.session_id;
            }
            if parsed.text.is_none() {
                parsed.text = line_parsed.text;
            }
            if parsed.error.is_none() {
                parsed.error = line_parsed.error;
            }
            if parsed.denied_actions.is_empty() {
                parsed.denied_actions = line_parsed.denied_actions;
            }
            if parsed.text.is_some() && parsed.session_id.is_some() {
                break;
            }
        }
    }
    parsed
}

fn extract_from_json_value(value: &serde_json::Value) -> ParsedCliOutput {
    let session_id = [
        "session_id",
        "conversation_id",
        "conversationId",
        "sessionId",
    ]
    .iter()
    .find_map(|key| value.get(*key).and_then(|v| v.as_str()).map(str::to_string));

    let text = ["result", "response", "output", "text", "message", "content"]
        .iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let error = value.get("error").and_then(|err| {
        err.as_str().map(str::to_string).or_else(|| {
            err.get("message")
                .and_then(|m| m.as_str())
                .map(str::to_string)
        })
    });

    ParsedCliOutput {
        text,
        session_id,
        error,
        denied_actions: extract_denied_actions(value),
    }
}

fn extract_denied_actions(value: &serde_json::Value) -> Vec<String> {
    let Some(actions) = value.get("denied_actions").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    actions
        .iter()
        .filter_map(|action| {
            if let Some(name) = action.as_str() {
                Some(name.trim().to_string()).filter(|s| !s.is_empty())
            } else {
                ["display_name", "name", "action", "tool"]
                    .iter()
                    .find_map(|key| {
                        action
                            .get(*key)
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
            }
        })
        .collect()
}

pub fn classify_cli_error(message: &str) -> ExternalAgentStatus {
    let lower = message.to_lowercase();
    if lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("quota")
        || lower.contains("resource_exhausted")
        || lower.contains("too many requests")
        || lower.contains("usage limit")
        || lower.contains("limit reached")
    {
        return ExternalAgentStatus::RateLimited;
    }

    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || lower.contains("not logged in")
        || lower.contains("login required")
        || lower.contains("authentication")
        || lower.contains("invalid api key")
    {
        return ExternalAgentStatus::AuthError;
    }

    ExternalAgentStatus::Error
}

async fn capture_git_status(work_dir: &Path) -> BTreeSet<String> {
    let mut cmd = util::command::new_command("git");
    cmd.args(["status", "--porcelain"])
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let Ok(output) = cmd.output().await else {
        return BTreeSet::new();
    };
    if !output.status.success() {
        return BTreeSet::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

async fn capture_git_diff_stat(work_dir: &Path) -> Option<String> {
    let mut cmd = util::command::new_command("git");
    cmd.args(["diff", "--stat"])
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let output = match cmd.output().await {
        Ok(output) => output,
        Err(error) => {
            log::debug!("failed to run git diff --stat in {work_dir:?}: {error}");
            return None;
        }
    };
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

pub fn compute_changed_files(before: &BTreeSet<String>, after: &BTreeSet<String>) -> Vec<String> {
    after
        .difference(before)
        .map(|line| {
            if line.len() > 3 {
                line[3..].trim().to_string()
            } else {
                line.trim().to_string()
            }
        })
        .collect()
}

fn truncate_output(text: &str) -> String {
    if text.chars().count() <= MAX_OUTPUT_CHARS {
        return text.to_string();
    }
    let prefix: String = text.chars().take(MAX_OUTPUT_CHARS / 2).collect();
    let suffix_start = text
        .char_indices()
        .rev()
        .nth(MAX_OUTPUT_CHARS / 2)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    format!(
        "{prefix}\n\n... [output truncated] ...\n\n{}",
        &text[suffix_start..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_cli_args_for_agy_investigate_and_fix() {
        let investigate_args = build_cli_args(
            "/home/user/.local/bin/agy",
            ExternalTaskKind::Investigate,
            "Find where auth tokens expire",
            Some("gemini-2.5-pro"),
            Some("high"),
            Some("conv-123"),
            180,
        );
        assert_eq!(
            investigate_args,
            vec![
                "--output-format",
                "json",
                "--mode",
                "auto",
                "--print-timeout",
                "180s",
                "--model",
                "gemini-2.5-pro",
                "--effort",
                "high",
                "--conversation",
                "conv-123",
                "--print=This is a read-only investigation task. Do not create, modify, or delete files and do not run mutating commands. Only inspect and report your findings.\n\nFind where auth tokens expire",
            ]
        );

        let fix_args = build_cli_args(
            "agy",
            ExternalTaskKind::Fix,
            "Fix the panic",
            None,
            None,
            None,
            300,
        );
        assert_eq!(
            fix_args,
            vec![
                "--output-format",
                "json",
                "--mode",
                "auto",
                "--print-timeout",
                "300s",
                "--print=Fix the panic",
            ]
        );
    }

    #[test]
    fn test_parse_cli_output_json_and_ndjson() {
        let json = r#"{"session_id":"abc-123","result":"Found the bug in auth.rs"}"#;
        let parsed = parse_cli_output(json);
        assert_eq!(parsed.session_id.as_deref(), Some("abc-123"));
        assert_eq!(parsed.text.as_deref(), Some("Found the bug in auth.rs"));

        let ndjson = "{\"conversationId\":\"s-42\"}\n{\"result\":\"Done\"}";
        let parsed_ndjson = parse_cli_output(ndjson);
        assert_eq!(parsed_ndjson.session_id.as_deref(), Some("s-42"));
        assert_eq!(parsed_ndjson.text.as_deref(), Some("Done"));
    }

    #[test]
    fn test_classify_cli_error() {
        assert_eq!(
            classify_cli_error("HTTP 429: RESOURCE_EXHAUSTED quota exceeded"),
            ExternalAgentStatus::RateLimited
        );
        assert_eq!(
            classify_cli_error("Error: rate limit reached, try again later"),
            ExternalAgentStatus::RateLimited
        );
        assert_eq!(
            classify_cli_error("401 Unauthorized: login required"),
            ExternalAgentStatus::AuthError
        );
        assert_eq!(
            classify_cli_error("syntax error in argument"),
            ExternalAgentStatus::Error
        );
    }

    #[test]
    fn test_compute_changed_files() {
        let before: BTreeSet<String> = [" M Cargo.toml".to_string()].into_iter().collect();
        let after: BTreeSet<String> = [
            " M Cargo.toml".to_string(),
            " M src/main.rs".to_string(),
            "?? src/new_file.rs".to_string(),
        ]
        .into_iter()
        .collect();
        let changed = compute_changed_files(&before, &after);
        assert_eq!(changed, vec!["src/main.rs", "src/new_file.rs"]);
    }

    #[test]
    fn test_supervisor_cooldown_prevents_hammering() {
        let mut state = SupervisorRuntimeState::default();
        let now = Instant::now();
        assert!(state.active_cooldown("agy", now).is_none());

        state.record_rate_limit("agy", now, 300, "429 quota".to_string());
        let (remaining, reason) = state
            .active_cooldown("agy", now + Duration::from_secs(10))
            .expect("cooldown should be active for agy");
        assert!(remaining >= 289 && remaining <= 290);
        assert_eq!(reason, "429 quota");

        assert!(
            state
                .active_cooldown("opencode", now + Duration::from_secs(10))
                .is_none()
        );

        assert!(
            state
                .active_cooldown("agy", now + Duration::from_secs(301))
                .is_none()
        );
    }

    #[test]
    fn test_build_cli_args_for_opencode_and_parse_models() {
        let args = build_cli_args(
            "opencode",
            ExternalTaskKind::Investigate,
            "Trace auth bug",
            Some("opencode/claude-haiku-5-5"),
            Some("high"),
            Some("sess-1"),
            120,
        );
        assert_eq!(
            args,
            vec![
                "run",
                "--format",
                "json",
                "--agent",
                "plan",
                "--model",
                "opencode/claude-haiku-5-5",
                "--variant",
                "high",
                "--session",
                "sess-1",
                "Trace auth bug",
            ]
        );

        let models = parse_models_list(
            "INFO starting\nFetching available models...\ngemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\nopencode/beam-free\nopencode/claude-haiku-5-5\nUsage: foo\n",
        );
        assert_eq!(
            models,
            vec![
                "gemini-4-hydrogen-high",
                "opencode/beam-free",
                "opencode/claude-haiku-5-5",
            ]
        );
    }

    #[test]
    fn test_parse_grouped_models_list_skips_vendor_headings() {
        let models = parse_grouped_models_list(
            "Available models  ·  112 models\n\nOpen Source\n\ndeepseek/deepseek-v4.1-flash            V4.1 reasoning (default)\nxiaomi/mimo-v2.6-flash                 efficient multimodal coding\nrecursive/flint-v1.1:free              FREE open-weight MoE\n\nAnthropic\n\nclaude-sonnet-5-5                       best combo of speed & intelligence\n",
        );
        assert_eq!(
            models,
            vec![
                "deepseek/deepseek-v4.1-flash",
                "xiaomi/mimo-v2.6-flash",
                "recursive/flint-v1.1:free",
                "claude-sonnet-5-5",
            ]
        );
    }

    #[gpui::test]
    #[allow(clippy::disallowed_methods)]
    async fn test_run_external_cli_tracks_changed_files_and_rate_limit(
        cx: &mut gpui::TestAppContext,
    ) {
        // `run_external_cli` waits on a real child process and git, which requires
        // the executor to park. The default test executor forbids parking.
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let work_dir = temp_dir.path();

        // Initialize a temporary git repo so git status/diff tracking is exercised.
        let init = util::command::new_std_command("git")
            .args(["init"])
            .current_dir(work_dir)
            .output()
            .unwrap();
        assert!(init.status.success());

        std::fs::write(work_dir.join("existing.txt"), "before\n").unwrap();
        let add = util::command::new_std_command("git")
            .args(["add", "existing.txt"])
            .current_dir(work_dir)
            .output()
            .unwrap();
        assert!(add.status.success());
        let commit = util::command::new_std_command("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ])
            .current_dir(work_dir)
            .output()
            .unwrap();
        assert!(commit.status.success());

        // Create a fake CLI script that modifies a tracked file, creates an untracked file,
        // and prints JSON output.
        let script_path = work_dir.join("fake-cli.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(
                &script_path,
                "#!/bin/sh\necho 'after' > existing.txt\necho 'new' > created.txt\necho '{\"conversation_id\":\"c-1\",\"response\":\"Applied changes\"}'\n",
            )
            .unwrap();
            let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).unwrap();
        }

        let input = DelegateExternalAgentInput {
            label: "Test".to_string(),
            task_kind: ExternalTaskKind::Fix,
            prompt: "Update files".to_string(),
            session_id: None,
            model: None,
            timeout_secs: Some(30),
        };
        let background = cx.executor().clone();
        let output = run_external_cli(
            script_path.to_str().unwrap(),
            work_dir,
            &input,
            None,
            None,
            30,
            &background,
        )
        .await
        .expect("fake CLI should succeed");

        assert_eq!(output.status, ExternalAgentStatus::Success);
        assert_eq!(output.session_id.as_deref(), Some("c-1"));
        assert_eq!(output.output, "Applied changes");
        assert!(output.changed_files.contains(&"existing.txt".to_string()));
        assert!(output.changed_files.contains(&"created.txt".to_string()));
        assert!(
            output
                .git_diff_stat
                .as_deref()
                .unwrap_or("")
                .contains("existing.txt")
        );

        // Now simulate a 429 rate limit error from the CLI.
        #[cfg(unix)]
        {
            std::fs::write(
                &script_path,
                "#!/bin/sh\necho 'HTTP 429 RESOURCE_EXHAUSTED: quota exceeded' >&2\nexit 1\n",
            )
            .unwrap();
        }
        let rate_limited = run_external_cli(
            script_path.to_str().unwrap(),
            work_dir,
            &input,
            None,
            None,
            30,
            &background,
        )
        .await
        .expect("rate limit outcome is returned as Ok with RateLimited status");
        assert_eq!(rate_limited.status, ExternalAgentStatus::RateLimited);
        assert!(rate_limited.fallback_guidance.is_some());
    }
}
