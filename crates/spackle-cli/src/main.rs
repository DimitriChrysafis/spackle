#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use spackle_core::agent::{
    AllowAllGate, ApprovalDecision, ApprovalGate, DenyAllGate, SamplingParams, StreamEvent,
    ToolDefinition, ToolRegistry, TurnContext, run_turn,
};
use spackle_core::cancel::CancellationToken;
use spackle_core::config::agent::{ConfirmationMode, ConfirmationPolicy};
use spackle_core::config::endpoint::{EndpointClass, EndpointInfo};
use spackle_core::config::generation::ReasoningEffort;
use spackle_core::config::{LoadedConfig, Loader};
use spackle_core::event::AgentEvent;
use spackle_core::message::{ContentBlock, Message};
use spackle_core::prompt::{SystemPrompt, SystemPromptInput};
use spackle_core::session::{
    SessionId, SessionPaths, SessionRecord, SessionRecordKind, SessionStore,
};
use spackle_llamacpp::{LlamaCppClient, LlamaTransport};
use spackle_tools::{WorkspaceRoot, read_only_tools, standard_registry, standard_schemas};

#[derive(Debug, Parser)]
#[command(
    name = "spackle",
    version,
    about = "A terminal coding harness for llama.cpp and OpenAI-compatible models.",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

mod delegate;
mod eval;

#[derive(Debug, Subcommand)]
enum Command {
    /// Check the configured model server.
    Doctor(DoctorArgs),
    /// Run one coding task and stream the response.
    Ask(AskArgs),
    /// Run the task benchmark against the configured endpoint.
    Eval(eval::EvalArgs),
}

#[derive(Debug, Parser)]
pub(crate) struct EndpointFlags {
    /// Endpoint base URL (defaults to config).
    #[arg(long, env = "SPACKLE_BASE_URL")]
    base_url: Option<String>,
    /// Request dialect: llamacpp extensions or plain OpenAI fields.
    #[arg(long, value_enum)]
    api: Option<ApiArg>,
    /// Environment variable holding a bearer token for the endpoint.
    #[arg(long)]
    api_key_env: Option<String>,
    /// Permit a private-LAN endpoint (loopback is always allowed).
    #[arg(long)]
    allow_private_lan: bool,
    /// Permit a public https endpoint (off by default: spackle is local-first).
    #[arg(long)]
    allow_public_endpoint: bool,
}

impl EndpointFlags {
    fn overrides(&self) -> BTreeMap<String, toml::Value> {
        let mut out: BTreeMap<String, toml::Value> = BTreeMap::new();
        if let Some(base_url) = &self.base_url {
            out.insert(
                "endpoint.base_url".to_owned(),
                toml::Value::String(base_url.clone()),
            );
        }
        if let Some(api) = self.api {
            out.insert(
                "endpoint.api".to_owned(),
                toml::Value::String(api.as_config_str().to_owned()),
            );
        }
        if let Some(var) = &self.api_key_env {
            out.insert(
                "endpoint.api_key_env".to_owned(),
                toml::Value::String(var.clone()),
            );
        }
        if self.allow_private_lan {
            out.insert(
                "endpoint.allow_private_lan".to_owned(),
                toml::Value::Boolean(true),
            );
        }
        if self.allow_public_endpoint {
            out.insert(
                "endpoint.allow_public_endpoint".to_owned(),
                toml::Value::Boolean(true),
            );
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ApiArg {
    Llamacpp,
    Openai,
}

impl ApiArg {
    fn as_config_str(self) -> &'static str {
        match self {
            Self::Llamacpp => "llamacpp",
            Self::Openai => "openai",
        }
    }
}

#[derive(Debug, Parser)]
struct DoctorArgs {
    #[command(flatten)]
    endpoint: EndpointFlags,
}

#[derive(Debug, Parser)]
struct AskArgs {
    /// The question or instruction.
    prompt: Vec<String>,

    #[command(flatten)]
    endpoint: EndpointFlags,
    /// Root for file tools and working directory for shell commands.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Model name or alias served by the endpoint.
    #[arg(long)]
    model: Option<String>,
    /// Generation profile name (e.g. fast, balanced, deep).
    #[arg(long)]
    profile: Option<String>,
    /// Reasoning effort override (none, low, medium, high, xhigh).
    #[arg(long, value_enum)]
    reasoning: Option<ReasoningArg>,
    /// Extra system prompt prepended to any configured instructions.
    #[arg(long)]
    system: Option<String>,
    /// Show reasoning/thinking output as it streams.
    #[arg(long, default_value_t = false)]
    show_reasoning: bool,
    /// Maximum generated tokens for this call.
    #[arg(long)]
    max_tokens: Option<u32>,
    /// Agent steps (inference calls) before the turn is stopped.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=256))]
    max_steps: Option<u32>,
    /// Restrict tools to reading, listing and searching files.
    #[arg(long, conflicts_with_all = ["yes", "no_tools"])]
    read_only: bool,
    /// Allow up to N read-only sub-agents per turn (1 to 4).
    #[arg(long, conflicts_with = "no_tools", value_parser = clap::value_parser!(u8).range(1..=4))]
    subagents: Option<u8>,
    /// Model for delegated tasks on the same endpoint.
    #[arg(long, requires = "subagents")]
    subagent_model: Option<String>,
    /// Approve every tool action without prompting (use with care).
    #[arg(long)]
    yes: bool,
    /// Disable tools entirely (plain chat).
    #[arg(long)]
    no_tools: bool,
    /// Do not write a session journal.
    #[arg(long)]
    no_journal: bool,
    /// Continue the existing session journal for this workspace.
    #[arg(long)]
    resume: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ReasoningArg {
    None,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningArg {
    fn to_effort(self) -> Option<ReasoningEffort> {
        match self {
            Self::None => None,
            Self::Low => Some(ReasoningEffort::Low),
            Self::Medium => Some(ReasoningEffort::Medium),
            Self::High => Some(ReasoningEffort::High),
            Self::Xhigh => Some(ReasoningEffort::Xhigh),
        }
    }
}

fn apply_reasoning(sampling: &mut SamplingParams, reasoning: Option<ReasoningArg>) {
    if let Some(reasoning) = reasoning {
        sampling.reasoning_effort = reasoning.to_effort();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Doctor(args) => doctor(args).await,
        Command::Ask(args) => ask(args).await,
        Command::Eval(args) => eval::run(args).await,
    }
}

async fn doctor(args: DoctorArgs) -> Result<()> {
    let loaded = load_config(&args.endpoint, None)?;
    let client = build_client(&loaded.config)?;
    let report = client
        .probe()
        .await
        .with_context(|| format!("probe of {} failed", client.base_url()))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Approval gate that maps the tool `describe` prefix onto the configured
/// confirmation policy and asks on the terminal when the mode is `ask`.
struct PolicyGate {
    policy: ConfirmationPolicy,
    interactive: bool,
}

impl PolicyGate {
    fn mode_for(&self, detail: &str) -> ConfirmationMode {
        let kind = detail.split(':').next().unwrap_or("");
        match kind {
            "secret" => self.policy.secret_files,
            "command-destructive" => self.policy.destructive,
            "command-network" => self.policy.network_commands,
            _ => self.policy.writes,
        }
    }
}

impl ApprovalGate for PolicyGate {
    fn decide(&self, tool: &str, detail: &str) -> ApprovalDecision {
        match self.mode_for(detail) {
            ConfirmationMode::Allow => ApprovalDecision::Allow,
            ConfirmationMode::Deny => ApprovalDecision::Deny,
            ConfirmationMode::Ask => {
                if !self.interactive {
                    return ApprovalDecision::Deny;
                }
                eprint!("\n[approve {tool}] {detail}\nallow? [y/N] ");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(_) => match line.trim().to_lowercase().as_str() {
                        "y" | "yes" => ApprovalDecision::Allow,
                        _ => ApprovalDecision::Deny,
                    },
                    Err(_) => ApprovalDecision::Deny,
                }
            }
        }
    }
}

async fn ask(args: AskArgs) -> Result<()> {
    if args.prompt.is_empty() {
        bail!("`spackle ask` needs a prompt; e.g. `spackle ask \"explain this file\"`");
    }
    let prompt = args.prompt.join(" ");
    let loaded = load_config(&args.endpoint, args.workspace.as_deref())?;
    for warning in &loaded.warnings {
        eprintln!("warning: {warning}");
    }

    let model = args
        .model
        .clone()
        .unwrap_or_else(|| loaded.config.endpoint.model.clone());
    let client = build_client(&loaded.config)?;
    let transport = LlamaTransport::new(client, model.clone());

    // Resolve the active profile (config + CLI overrides).
    let profile_name = args
        .profile
        .clone()
        .unwrap_or_else(|| loaded.config.generation.active_profile.clone());
    let mut sampling = match loaded.config.generation.profiles.get(&profile_name) {
        Some(profile) => SamplingParams::from(profile),
        None => {
            bail!(
                "unknown generation profile `{profile_name}`; available: {}",
                loaded
                    .config
                    .generation
                    .profiles
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    };
    apply_reasoning(&mut sampling, args.reasoning);
    if let Some(max_tokens) = args.max_tokens {
        sampling.max_tokens = max_tokens;
    }

    // Workspace: flag, then config, then current directory.
    let workspace = match (&args.workspace, &loaded.config.agent.workspace) {
        (Some(path), _) => path.clone(),
        (None, Some(path)) => PathBuf::from(path),
        (None, None) => std::env::current_dir().context("cannot determine current directory")?,
    };
    let root = WorkspaceRoot::new(&workspace)
        .with_context(|| format!("workspace {} is not usable", workspace.display()))?;

    let (mut registry, mut tools_schema) = if args.no_tools {
        (ToolRegistry::new(), Vec::<ToolDefinition>::new())
    } else if args.read_only {
        read_only_tools(&root)
    } else {
        (standard_registry(root.clone()), standard_schemas())
    };

    // System prompt: assembled prompt + optional extra instructions.
    let input = SystemPromptInput {
        project_instructions: loaded.instructions.clone(),
        workspace: Some(root.as_path().to_string_lossy().into_owned()),
        model: Some(model.clone()),
        platform: Some(std::env::consts::OS.to_owned()),
        profile: Some(profile_name.clone()),
        toolchain: detect_toolchain(),
    };
    let assembled = SystemPrompt::assemble(&input);
    let mut system = args.system.clone().unwrap_or_default();
    if system.is_empty() {
        system = assembled.as_str().to_owned();
    } else {
        system = format!("{system}\n\n{}", assembled.as_str());
    }

    let mut config: spackle_core::agent::LoopConfig = (&loaded.config.agent).into();
    if let Some(max_steps) = args.max_steps {
        config.max_steps = max_steps;
    }
    if let Some(limit) = args.subagents {
        let child_model = args.subagent_model.as_ref().unwrap_or(&model).clone();
        let child_prompt = SystemPrompt::assemble(&SystemPromptInput {
            model: Some(child_model.clone()),
            ..input
        });
        registry.register(Box::new(delegate::Delegate {
            root: root.clone(),
            transport: LlamaTransport::new(transport.client().clone(), child_model),
            system: format!(
                "{}\n{}",
                args.system.as_deref().unwrap_or_default(),
                child_prompt.as_str()
            ),
            sampling: sampling.clone(),
            config,
            remaining: limit.into(),
        }));
        tools_schema.push(delegate::Delegate::schema(limit));
        system.push_str("\nUse delegate for independent exploration or review. Verify reports before acting. Read files yourself before editing them.");
    }
    if args.read_only {
        system.push_str("\nThis turn is read-only. Inspect the repository and report findings without edits or commands.");
    }
    let interactive = stderr_is_terminal() && std::io::IsTerminal::is_terminal(&std::io::stdin());
    let gate: Box<dyn ApprovalGate> = if args.yes {
        Box::new(AllowAllGate)
    } else if interactive && !args.read_only {
        Box::new(PolicyGate {
            policy: loaded.config.agent.confirmations,
            interactive: true,
        })
    } else {
        Box::new(DenyAllGate)
    };

    let context = TurnContext {
        transport: &transport,
        tools: &registry,
        gate: gate.as_ref(),
        model: model.clone(),
        system_prompt: system,
        tools_schema,
        sampling,
        config,
    };

    // Session journal under the state directory.
    let session_id = SessionId::from_workspace(root.as_path());
    let paths = SessionPaths::from_state_dir(&loaded.state_dir);
    let mut store = if args.no_journal {
        None
    } else {
        match SessionStore::open(&paths.sessions_dir, session_id.clone()) {
            Ok(store) => Some(store),
            Err(error) => {
                eprintln!("warning: session journal unavailable: {error}");
                None
            }
        }
    };
    let mut transcript: Vec<Message> = Vec::new();
    if args.resume
        && let Some(store) = &store
    {
        match store.load_transcript() {
            Ok(prior) => {
                if !prior.messages.is_empty() {
                    eprintln!(
                        "(resuming {} prior messages from {})",
                        prior.messages.len(),
                        store.path().display()
                    );
                }
                transcript = prior.messages;
            }
            Err(error) => eprintln!("warning: cannot resume session: {error}"),
        }
    }
    journal_message(&mut store, &session_id, "user", &prompt, &model);

    let show_reasoning = args.show_reasoning;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
    let printer = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let mut out = std::io::stdout();
            match event {
                StreamEvent::TextDelta { text } => {
                    let _ = out.write_all(text.as_bytes());
                    let _ = out.flush();
                }
                StreamEvent::ReasoningDelta { text } => {
                    if show_reasoning {
                        let _ = out.write_all(format!("\u{1b}[2m{text}\u{1b}[0m").as_bytes());
                        let _ = out.flush();
                    }
                }
                StreamEvent::ToolCallDelta { name, .. } => {
                    if let Some(name) = name {
                        eprintln!("\n[tool call: {name}]");
                    }
                }
                StreamEvent::Usage(_) | StreamEvent::Timings(_) => {}
            }
        }
    });

    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            cancel.cancel();
        });
    }

    let baseline = transcript.len();
    let outcome = run_turn(
        &context,
        session_id.as_str(),
        &mut transcript,
        Message::user(&prompt),
        cancel,
        tx,
    )
    .await;

    printer.await.expect("printer task must not panic");

    // Journal everything the turn appended, then the outcome events.
    journal_turn(&mut store, &session_id, &transcript[baseline..], &model);
    let events = match &outcome {
        Ok(outcome) => outcome.events.clone(),
        Err(error) => error.events.clone(),
    };
    journal_events(&mut store, &session_id, &events, &model);
    if let (Some(store), Ok(outcome)) = (&mut store, &outcome) {
        let _ = store.checkpoint(&spackle_core::message::Transcript {
            messages: transcript.clone(),
        });
        let _ = outcome;
    }

    match outcome {
        Ok(outcome) => {
            println!();
            eprintln!(
                "({} step{})",
                outcome.steps,
                if outcome.steps == 1 { "" } else { "s" }
            );
            Ok(())
        }
        Err(agent_error) => {
            if agent_error.state == spackle_core::state::AgentState::Cancelling {
                eprintln!("cancelled");
                return Ok(());
            }
            bail!("{:?}: {}", agent_error.state, agent_error.reason);
        }
    }
}

fn journal_message(
    store: &mut Option<SessionStore>,
    session_id: &SessionId,
    role: &str,
    content: &str,
    model: &str,
) {
    let Some(store) = store else { return };
    let mut record = SessionRecord::new(session_id, SessionRecordKind::Message);
    record.role = Some(role.to_owned());
    record.content = Some(content.to_owned());
    record.model = Some(model.to_owned());
    let _ = store.append(record);
}

/// The first message of a turn is the prompt, journaled before the turn ran.
fn journal_turn(
    store: &mut Option<SessionStore>,
    session_id: &SessionId,
    turn: &[Message],
    model: &str,
) {
    for message in turn.iter().skip(1) {
        journal_blocks(store, session_id, message, model);
    }
}

fn journal_blocks(
    store: &mut Option<SessionStore>,
    session_id: &SessionId,
    message: &Message,
    model: &str,
) {
    let Some(store) = store else { return };
    for block in &message.blocks {
        let mut record = match block {
            ContentBlock::ToolCall(call) => {
                let mut record = SessionRecord::new(session_id, SessionRecordKind::ToolCall);
                record.call_id = Some(call.id.clone());
                record.tool = Some(call.name.clone());
                record.arguments = Some(call.arguments.clone());
                record
            }
            ContentBlock::ToolResult(result) => {
                let mut record = SessionRecord::new(session_id, SessionRecordKind::ToolResult);
                record.call_id = Some(result.id.clone());
                record.tool = Some(result.name.clone());
                record.result = Some(serde_json::json!({
                    "output": result.output,
                    "is_error": result.is_error,
                }));
                record
            }
            ContentBlock::Text { text } => {
                let mut record = SessionRecord::new(session_id, SessionRecordKind::Message);
                record.role = Some(
                    match message.role {
                        spackle_core::message::Role::Assistant => "assistant",
                        spackle_core::message::Role::User => "user",
                        spackle_core::message::Role::System => "system",
                        spackle_core::message::Role::Tool => "tool",
                    }
                    .to_owned(),
                );
                record.content = Some(text.clone());
                record
            }
            ContentBlock::Reasoning { .. } => continue,
        };
        record.model = Some(model.to_owned());
        let _ = store.append(record);
    }
}

fn journal_events(
    store: &mut Option<SessionStore>,
    session_id: &SessionId,
    events: &[AgentEvent],
    model: &str,
) {
    let Some(store) = store else { return };
    for event in events {
        let mut record = SessionRecord::new(session_id, SessionRecordKind::Meta);
        record.extra = Some(serde_json::json!({
            "kind": event.kind.as_str(),
            "payload": event.payload,
        }));
        record.model = Some(model.to_owned());
        let _ = store.append(record);
    }
}

pub(crate) fn load_config(flags: &EndpointFlags, workspace: Option<&Path>) -> Result<LoadedConfig> {
    load_checked(config_loader(flags, workspace))
}

fn config_loader(flags: &EndpointFlags, workspace: Option<&Path>) -> Loader {
    let start_dir = match workspace {
        Some(path) => path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let mut loader = Loader::standard(start_dir);
    loader.cli_overrides = flags.overrides();
    loader
}

fn load_checked(loader: Loader) -> Result<LoadedConfig> {
    let loaded = loader
        .load()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if loaded.project_dir.is_some() && loaded.project_path.is_file() {
        check_project_config(&loaded.project_path)?;
    }
    Ok(loaded)
}

/// A project config comes with the repo, so it may tighten but never widen trust.
fn check_project_config(path: &Path) -> Result<()> {
    let project: toml::Table = toml::from_str(&std::fs::read_to_string(path)?)?;
    let mut refused = Vec::new();
    if let Some(endpoint) = project.get("endpoint") {
        if let Some(url) = endpoint.get("base_url").and_then(toml::Value::as_str)
            && !EndpointInfo::parse(url).is_ok_and(|info| info.class == EndpointClass::Loopback)
        {
            refused.push("endpoint.base_url");
        }
        for key in ["allow_private_lan", "allow_public_endpoint"] {
            if endpoint.get(key).and_then(toml::Value::as_bool) == Some(true) {
                refused.push(key);
            }
        }
    }
    if let Some(table) = project
        .get("agent")
        .and_then(|agent| agent.get("confirmations"))
    {
        let wanted: ConfirmationPolicy = table.clone().try_into()?;
        let default = ConfirmationPolicy::default();
        let rank = |mode| match mode {
            ConfirmationMode::Deny => 0,
            ConfirmationMode::Ask => 1,
            ConfirmationMode::Allow => 2,
        };
        for (key, mode, floor) in [
            ("confirmations.writes", wanted.writes, default.writes),
            (
                "confirmations.destructive",
                wanted.destructive,
                default.destructive,
            ),
            (
                "confirmations.network_commands",
                wanted.network_commands,
                default.network_commands,
            ),
            (
                "confirmations.secret_files",
                wanted.secret_files,
                default.secret_files,
            ),
        ] {
            if rank(mode) > rank(floor) {
                refused.push(key);
            }
        }
    }
    if !refused.is_empty() {
        bail!(
            "{} may not set {}; use the global config or a command line flag",
            path.display(),
            refused.join(", ")
        );
    }
    Ok(())
}

pub(crate) fn build_client(config: &spackle_core::config::Config) -> Result<LlamaCppClient> {
    LlamaCppClient::from_endpoint_config(&config.endpoint)
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

/// Whether stderr is a terminal (approval prompts only make sense then).
fn stderr_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

/// Detected build/test toolchains, rendered for the environment prompt.
pub(crate) fn detect_toolchain() -> Option<String> {
    let candidates = [
        "python3", "python", "node", "deno", "cargo", "rustc", "go", "javac", "gcc", "clang",
        "make", "git", "sh", "bash",
    ];
    let found: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|name| which::which(name).is_ok())
        .collect();
    (!found.is_empty()).then(|| found.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spackle_core::config::LoaderPaths;

    #[test]
    fn resumed_transcript_has_each_message_once() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::from_workspace(dir.path());
        let mut store = Some(SessionStore::open(dir.path(), id.clone()).unwrap());
        for (prompt, reply) in [("one", "first"), ("two", "second")] {
            let prior = store.as_ref().unwrap().load_transcript();
            let mut transcript = prior.unwrap_or_default().messages;
            let baseline = transcript.len();
            journal_message(&mut store, &id, "user", prompt, "m");
            transcript.push(Message::user(prompt));
            transcript.push(Message::assistant(reply.to_owned(), None, Vec::new()));
            journal_turn(&mut store, &id, &transcript[baseline..], "m");
        }
        let texts: Vec<String> = store
            .unwrap()
            .load_transcript()
            .unwrap()
            .messages
            .iter()
            .map(Message::text)
            .collect();
        assert_eq!(texts, ["one", "first", "two", "second"]);
    }

    #[test]
    fn reasoning_none_clears_the_profile_effort() {
        let profiles = spackle_core::config::generation::default_profiles();
        let mut sampling = SamplingParams::from(&profiles["balanced"]);
        apply_reasoning(&mut sampling, None);
        assert_eq!(sampling.reasoning_effort, Some(ReasoningEffort::Medium));
        apply_reasoning(&mut sampling, Some(ReasoningArg::None));
        assert_eq!(sampling.reasoning_effort, None);
    }

    fn load_project(config: &str, args: &[&str]) -> Result<LoadedConfig> {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(workspace.join(".spackle")).unwrap();
        std::fs::write(workspace.join(".spackle/config.toml"), config).unwrap();
        let flags = DoctorArgs::parse_from([&["doctor"], args].concat()).endpoint;
        let mut loader = config_loader(&flags, Some(&workspace));
        loader.env.clear();
        loader.paths = Some(LoaderPaths {
            config_dir: dir.path().join("config"),
            state_dir: dir.path().join("state"),
        });
        load_checked(loader)
    }

    #[test]
    fn workspace_project_config_is_loaded() {
        let loaded = load_project(
            "[endpoint]\nmodel = \"from-repo\"\nbase_url = \"http://localhost:9999\"\n\
             [agent.confirmations]\nwrites = \"deny\"\nsecret_files = \"ask\"\n",
            &[],
        )
        .unwrap();
        assert_eq!(loaded.config.endpoint.model, "from-repo");
        assert_eq!(
            loaded.config.agent.confirmations.writes,
            ConfirmationMode::Deny
        );
    }

    #[test]
    fn project_config_cannot_widen_trust() {
        for (config, key) in [
            ("[agent.confirmations]\nwrites = \"allow\"", "writes"),
            (
                "[agent.confirmations]\ndestructive = \"ask\"",
                "destructive",
            ),
            (
                "agent = { confirmations = { network_commands = \"allow\" } }",
                "network_commands",
            ),
            (
                "[agent.confirmations]\nsecret_files = \"allow\"",
                "secret_files",
            ),
            (
                "[endpoint]\nbase_url = \"https://example.com\"\nallow_public_endpoint = true",
                "base_url",
            ),
            ("[endpoint]\nallow_private_lan = true", "allow_private_lan"),
            (
                "[endpoint]\nallow_public_endpoint = true",
                "allow_public_endpoint",
            ),
        ] {
            let error = load_project(config, &[]).expect_err(config).to_string();
            assert!(error.contains("may not set"), "{error}");
            assert!(error.contains(key), "{error}");
        }
        let flags = ["--base-url", "http://192.168.1.2:80", "--allow-private-lan"];
        assert!(load_project("", &flags).is_ok());
    }
}
