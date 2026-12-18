#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use spackle_core::agent::SamplingParams;
use spackle_core::config::agent::{ConfirmationMode, ConfirmationPolicy};
use spackle_core::config::endpoint::{EndpointClass, EndpointInfo};
use spackle_core::config::generation::ReasoningEffort;
use spackle_core::config::{LoadedConfig, Loader};
use spackle_llamacpp::{LlamaCppClient, LlamaTransport};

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

mod approval;
mod conversation;
mod delegate;
mod eval;

#[derive(Debug, Subcommand)]
enum Command {
    /// Check the configured model server.
    Doctor(DoctorArgs),
    /// Run one coding task and stream the response.
    Ask {
        #[command(flatten)]
        args: RunArgs,
        /// Print one JSON object with the answer, step count and tool metadata.
        #[arg(long, conflicts_with = "show_reasoning")]
        json: bool,
        #[arg(long, conflicts_with_all=["read_only","no_tools","show_reasoning"], help="Require a successful edit_file or write_file call")]
        require_edit: bool,
        #[arg(long, value_name="COMMAND",conflicts_with_all=["read_only","no_tools","show_reasoning"],help="Run a final shell check and fail if it does not pass")]
        check: Option<String>,
    },
    /// Start a conversation in the current workspace.
    Chat(RunArgs),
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
    #[arg(long, help = "Print the full probe as JSON")]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointFlags,
}

#[derive(Debug, Parser)]
struct RunArgs {
    /// Initial question or instruction.
    prompt: Vec<String>,

    #[command(flatten)]
    endpoint: EndpointFlags,
    /// Root for file tools and working directory for shell commands.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Model ID (auto selects a single available model).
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
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_tokens: Option<u32>,
    /// Agent steps (inference calls) before the turn is stopped.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=256))]
    max_steps: Option<u32>,
    /// Stop the turn after this many seconds.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    timeout: Option<u64>,
    /// Restrict tools to reading, listing and searching files.
    #[arg(long, conflicts_with_all = ["yes", "no_tools"])]
    read_only: bool,
    /// Allow up to N read-only sub-agents per turn (1 to 4).
    #[arg(long, conflicts_with = "no_tools", value_parser = clap::value_parser!(u8).range(1..=4))]
    subagents: Option<u8>,
    #[arg(
        long,
        conflicts_with = "no_tools",
        value_name = "TASK",
        help = "Run a read-only task before the first answer (repeat up to four times)"
    )]
    delegate: Vec<String>,
    /// Model for delegated tasks on the same endpoint.
    #[arg(long)]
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
    #[arg(long, conflicts_with = "no_journal")]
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
        sampling.enable_thinking = Some(reasoning != ReasoningArg::None);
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
        Command::Ask {
            args,
            json,
            require_edit,
            check,
        } => {
            conversation::run(
                args,
                conversation::Mode::Ask {
                    json,
                    require_edit,
                    check,
                },
            )
            .await
        }
        Command::Chat(args) => conversation::run(args, conversation::Mode::Chat).await,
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
    if args.json || !std::io::stdout().is_terminal() {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", report.base_url);
        if let Some(models) = report.models.body["data"].as_array() {
            for id in models.iter().filter_map(|model| model["id"].as_str()) {
                println!("  {id}");
            }
            if models.is_empty() {
                println!("No models available.");
            }
        }
    }
    if !report.models.supported {
        bail!(
            "model discovery failed at {}v1/models (HTTP {})",
            report.base_url,
            report.models.status
        );
    }
    Ok(())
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
        if endpoint.get("api_key_env").is_some() {
            refused.push("endpoint.api_key_env");
        }
        for key in ["allow_private_lan", "allow_public_endpoint"] {
            if endpoint.get(key).and_then(toml::Value::as_bool) == Some(true) {
                refused.push(key);
            }
        }
    }
    if project
        .get("agent")
        .is_some_and(|agent| agent.get("workspace").is_some())
    {
        refused.push("agent.workspace");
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

async fn build_transport(
    config: &spackle_core::config::Config,
    requested: Option<&str>,
) -> Result<LlamaTransport> {
    let client = build_client(config)?;
    let name = requested.unwrap_or(&config.endpoint.model).trim();
    let model = if name == "auto" {
        let models = client
            .list_models()
            .await
            .context("model discovery failed, use --model to select a model directly")?;
        let ids: Vec<_> = models
            .iter()
            .map(|model| model.id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        match ids.as_slice() {
            [id] => (*id).to_owned(),
            [] => bail!(
                "no models listed at {}v1/models, load one or specify --model",
                client.base_url()
            ),
            _ => bail!("choose a model with --model from {}", ids.join(", ")),
        }
    } else if name.is_empty() {
        bail!("--model requires a model ID");
    } else {
        name.to_owned()
    };
    Ok(LlamaTransport::new(client, model))
}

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
    fn reasoning_none_clears_the_profile_effort() {
        let profiles = spackle_core::config::generation::default_profiles();
        let mut sampling = SamplingParams::from(&profiles["balanced"]);
        apply_reasoning(&mut sampling, None);
        assert_eq!(sampling.reasoning_effort, Some(ReasoningEffort::Medium));
        apply_reasoning(&mut sampling, Some(ReasoningArg::None));
        assert_eq!(sampling.reasoning_effort, None);
        assert_eq!(sampling.enable_thinking, Some(false));
        apply_reasoning(&mut sampling, Some(ReasoningArg::High));
        assert_eq!(sampling.enable_thinking, Some(true));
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
            ("[agent]\nworkspace = '/'", "agent.workspace"),
            ("[endpoint]\napi_key_env = 'TOKEN'", "api_key_env"),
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
