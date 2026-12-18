use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use rustyline::{DefaultEditor, error::ReadlineError};
use spackle_core::agent::{
    AllowAllGate, ApprovalGate, DenyAllGate, LoopConfig, SamplingParams, StreamEvent,
    ToolDefinition, ToolRegistry, TurnContext, TurnTools, run_turn_with_tools,
};
use spackle_core::cancel::CancellationToken;
use spackle_core::config::LoadedConfig;
use spackle_core::event::EventKind;
use spackle_core::message::{ContentBlock, Message, Role, ToolCall, Transcript};
use spackle_core::prompt::{SystemPrompt, SystemPromptInput};
use spackle_core::session::{SessionId, SessionPaths, SessionStore};
use spackle_llamacpp::LlamaTransport;
use spackle_tools::{WorkspaceRoot, read_only_tools, standard_registry, standard_schemas};

use super::{
    RunArgs, apply_reasoning, approval::PolicyGate, build_transport, delegate, detect_toolchain,
    load_config,
};

pub enum Mode {
    Ask {
        json: bool,
        require_edit: bool,
        check: Option<String>,
    },
    Chat,
}

struct Harness {
    root: WorkspaceRoot,
    transport: LlamaTransport,
    input: SystemPromptInput,
    sampling: SamplingParams,
    config: LoopConfig,
    gate: Box<dyn ApprovalGate>,
}

impl Harness {
    async fn new(args: &RunArgs, loaded: LoadedConfig, interactive: bool) -> Result<Self> {
        let transport = build_transport(&loaded.config, args.model.as_deref()).await?;
        let model = transport.model().to_owned();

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

        let workspace = match (&args.workspace, &loaded.config.agent.workspace) {
            (Some(path), _) => path.clone(),
            (None, Some(path)) => PathBuf::from(path),
            (None, None) => {
                std::env::current_dir().context("cannot determine current directory")?
            }
        };
        let root = WorkspaceRoot::new(&workspace)
            .with_context(|| format!("workspace {} is not usable", workspace.display()))?;

        let instructions = root.as_path().join("AGENTS.md");
        let project_instructions = loaded.instructions.or_else(|| {
            let metadata = instructions.symlink_metadata().ok()?;
            if !metadata.is_file() || metadata.len() > 64 * 1024 {
                return None;
            }
            std::fs::read_to_string(instructions).ok()
        });
        let input = SystemPromptInput {
            project_instructions,
            workspace: Some(root.as_path().to_string_lossy().into_owned()),
            model: Some(model.clone()),
            platform: Some(std::env::consts::OS.to_owned()),
            profile: Some(profile_name),
            toolchain: detect_toolchain(),
        };
        let mut config: LoopConfig = (&loaded.config.agent).into();
        if let Some(max_steps) = args.max_steps {
            config.max_steps = max_steps;
        }
        if let Some(seconds) = args.timeout {
            config.max_turn_seconds = seconds;
        }
        let gate: Box<dyn ApprovalGate> = if args.yes {
            Box::new(AllowAllGate)
        } else if interactive && !args.read_only {
            Box::new(PolicyGate {
                policy: loaded.config.agent.confirmations,
            })
        } else {
            Box::new(DenyAllGate)
        };
        Ok(Self {
            root,
            transport,
            input,
            sampling,
            config,
            gate,
        })
    }

    fn tools(&self, args: &RunArgs) -> (ToolRegistry, Vec<ToolDefinition>, String) {
        let Self {
            root,
            transport,
            input,
            sampling,
            config,
            ..
        } = self;
        let (mut registry, mut tools_schema) = if args.no_tools {
            (ToolRegistry::new(), Vec::<ToolDefinition>::new())
        } else if args.read_only {
            read_only_tools(root)
        } else {
            (standard_registry(root.clone()), standard_schemas())
        };

        let assembled = SystemPrompt::assemble(input);
        let mut system = args.system.clone().unwrap_or_default();
        if system.is_empty() {
            system = assembled.as_str().to_owned();
        } else {
            system = format!("{system}\n\n{}", assembled.as_str());
        }

        let assigned = args.delegate.len() as u8;
        let limit = args.subagents.unwrap_or(assigned);
        if limit > 0 {
            let child_model = args
                .subagent_model
                .as_deref()
                .unwrap_or_else(|| transport.model())
                .to_owned();
            let child_prompt = SystemPrompt::assemble(&SystemPromptInput {
                model: Some(child_model.clone()),
                ..input.clone()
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
                config: *config,
                limit,
                issued: 0.into(),
            }));
            if assigned < limit {
                tools_schema.push(delegate::Delegate::schema(limit - assigned));
                system.push_str("\nSend independent delegation requests together.");
            }
            system.push_str("\nTreat worker reports as leads and the quoted source as evidence. Verify conclusions against the source files yourself, especially when combining reports. Read a file before editing it.");
        }
        if args.read_only {
            system.push_str("\nThis turn is read-only. Inspect the repository and report findings without edits or commands.");
        }
        if !args.no_tools && !args.read_only {
            system.push_str("\nFor implementation requests, apply changes with edit_file or write_file. A proposed diff leaves the workspace unchanged. Read each target file yourself first. Run requested checks with run_command and inspect the exit code. Only report edits and test results confirmed by tools.");
        }
        (registry, tools_schema, system)
    }
}

pub async fn run(mut args: RunArgs, mode: Mode) -> Result<()> {
    if args.delegate.len() > usize::from(args.subagents.unwrap_or(4)) {
        bail!(
            "too many --delegate tasks for this turn (limit {})",
            args.subagents.unwrap_or(4)
        );
    }
    if args.delegate.iter().any(|task| !delegate::valid_task(task)) {
        bail!("--delegate needs a task of 1 to 4096 characters");
    }
    if args.subagent_model.is_some() && args.delegate.is_empty() && args.subagents.is_none() {
        bail!("--subagent-model needs --subagents or --delegate");
    }
    let (chat, json, require_edit, check) = match mode {
        Mode::Ask {
            json,
            require_edit,
            check,
        } => (false, json, require_edit, check),
        Mode::Chat => (true, false, false, None),
    };
    if check
        .as_deref()
        .is_some_and(|command| command.trim().is_empty())
    {
        bail!("--check needs a command");
    }
    let buffered = require_edit || check.is_some();
    let mut initial = (!args.prompt.is_empty()).then(|| args.prompt.join(" "));
    if !chat && initial.as_deref().is_none_or(|s| s.trim().is_empty()) {
        bail!("spackle ask needs a prompt");
    }
    let loaded = load_config(&args.endpoint, args.workspace.as_deref())?;
    for warning in &loaded.warnings {
        eprintln!("warning: {warning}");
    }

    let paths = SessionPaths::from_state_dir(&loaded.state_dir);
    let interactive = std::io::stderr().is_terminal() && std::io::stdin().is_terminal();
    let harness = Harness::new(&args, loaded, interactive).await?;
    let model = harness.transport.model();
    let session_id = SessionId::from_workspace(harness.root.as_path());
    let mut store = (!args.no_journal)
        .then(|| SessionStore::open(&paths.sessions_dir, session_id.clone()))
        .transpose()?;
    let mut transcript = Transcript::default();
    if args.resume
        && let Some(store) = &store
        && store.path().exists()
    {
        transcript = store.load_transcript()?;
        eprintln!("resumed {} messages", transcript.messages.len());
    }
    let mut editor = (chat && interactive && std::io::stdout().is_terminal())
        .then(DefaultEditor::new)
        .transpose()?;
    if editor.is_some() {
        eprintln!(
            "{} in {}  /help for commands",
            model,
            harness.root.as_path().display()
        );
    }
    loop {
        let prompt = if let Some(prompt) = initial.take() {
            prompt
        } else if let Some(editor) = &mut editor {
            match editor.readline("spackle> ") {
                Ok(line) => {
                    editor.add_history_entry(line.as_str())?;
                    line
                }
                Err(ReadlineError::Interrupted) => continue,
                Err(ReadlineError::Eof) => break,
                Err(err) => return Err(err.into()),
            }
        } else {
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line)? == 0 {
                break;
            }
            line
        };
        let prompt = prompt.trim();
        if chat {
            match prompt {
                "" => continue,
                "/exit" | "/quit" => break,
                "/help" => {
                    eprintln!(
                        "/status   show model and workspace\n/compact  keep questions and final answers\n/clear    reset the conversation\n/exit     leave chat"
                    );
                    continue;
                }
                "/status" => {
                    eprintln!(
                        "{} in {}\n{} messages, sub-agent limit {}",
                        model,
                        harness.root.as_path().display(),
                        transcript.messages.len(),
                        args.subagents.unwrap_or(args.delegate.len() as u8)
                    );
                    continue;
                }
                "/compact" | "/clear" => {
                    if prompt == "/compact" {
                        compact(&mut transcript);
                    } else {
                        transcript.messages.clear();
                    }
                    if let Some(store) = &mut store {
                        store.checkpoint(&transcript)?;
                    }
                    eprintln!("{} messages retained", transcript.messages.len());
                    continue;
                }
                _ => {}
            }
        }

        let (registry, tools_schema, mut system_prompt) = harness.tools(&args);
        if check.is_some() {
            system_prompt.push_str("\nSpackle will run a separate verification command after your answer. Describe the change and leave the final check to Spackle.");
        }
        let context = TurnContext {
            transport: &harness.transport,
            tools: &registry,
            gate: harness.gate.as_ref(),
            model: model.to_owned(),
            system_prompt,
            tools_schema,
            sampling: harness.sampling.clone(),
            config: LoopConfig {
                require_edit,
                ..harness.config
            },
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let printer = tokio::spawn(print_stream(rx, json, buffered, args.show_reasoning));

        let cancel = CancellationToken::new();
        let signal = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    cancel.cancel();
                }
            }
        });
        let baseline = transcript.messages.len();
        let user = Message::user(prompt);
        let initial_calls = args
            .delegate
            .drain(..)
            .enumerate()
            .map(|(i, task)| ToolCall {
                id: format!("worker_{}_{i}", &user.id[..8]),
                name: "delegate".into(),
                arguments: serde_json::json!({"task":task}),
            })
            .collect();
        let turn_tools = TurnTools {
            initial: initial_calls,
            check: check.as_ref().map(|command| ToolCall {
                id: format!("check_{}", &user.id[..8]),
                name: "run_command".into(),
                arguments: serde_json::json!({"command":command}),
            }),
        };
        let outcome = run_turn_with_tools(
            &context,
            session_id.as_str(),
            &mut transcript.messages,
            user,
            turn_tools,
            cancel,
            tx,
        )
        .await;
        signal.abort();
        printer.await?;
        if outcome.is_ok() && check.is_some() {
            eprintln!("check passed");
        }
        if !json && !buffered {
            println!();
        }

        let events = match &outcome {
            Ok(outcome) => &outcome.events,
            Err(error) => &error.events,
        };
        if let Some(store) = &mut store {
            store.append_turn(
                &transcript.messages[baseline..],
                events,
                model,
                baseline == 0,
            )?;
        }
        match outcome {
            Ok(outcome) if json => {
                let tools: Vec<_> = outcome
                    .events
                    .iter()
                    .filter(|event| event.kind == EventKind::ToolCallFinished)
                    .map(|event| &event.payload)
                    .collect();
                println!(
                    "{}",
                    serde_json::json!({"model":model,"steps":outcome.steps,"response":outcome.final_text,"tools":tools})
                );
            }
            Ok(outcome) => {
                if buffered {
                    println!("{}", outcome.final_text);
                }
                eprintln!(
                    "({} step{})",
                    outcome.steps,
                    if outcome.steps == 1 { "" } else { "s" }
                );
            }
            Err(error) if chat && interactive => {
                transcript.messages.truncate(baseline);
                eprintln!("{}", error.reason);
            }
            Err(error) => bail!("{}", error.reason),
        }
        if !chat {
            break;
        }
    }
    Ok(())
}

async fn print_stream(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<StreamEvent>,
    json: bool,
    buffered: bool,
    show_reasoning: bool,
) {
    while let Some(event) = rx.recv().await {
        if json || (buffered && matches!(event, StreamEvent::TextDelta { .. })) {
            continue;
        }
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
}

fn compact(transcript: &mut Transcript) {
    transcript
        .messages
        .retain_mut(|message| match message.role {
            Role::Assistant => {
                if message
                    .blocks
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolCall(_)))
                {
                    return false;
                }
                message
                    .blocks
                    .retain(|block| matches!(block, ContentBlock::Text { .. }));
                !message.blocks.is_empty()
            }
            Role::Tool => false,
            Role::User | Role::System => true,
        });
}
