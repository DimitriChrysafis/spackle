# Spackle

Spackle is a terminal coding harness written in Rust. Connect it to llama.cpp or an OpenAI-compatible server to explore a project, delegate a review, edit files, and run tests from one conversation.

## Start a session

Install the CLI from this repository with Rust 1.89. Start a model server that supports streaming Chat Completions and tool calls. The default address is `http://127.0.0.1:8080`.

```sh
cargo install --locked --path crates/spackle-cli
spackle doctor
spackle chat --model my-model --subagents 2
```

Use the model ID listed by `doctor`. Run Spackle in the project you want to work on or pass `--workspace`. For LM Studio or another OpenAI-compatible server, add `--api openai --base-url http://127.0.0.1:1234`. Spackle appends `/v1/chat/completions` to the base URL.

Try a task that spans the UI and the backend.

> The save button sometimes sends two requests. Have one agent trace the click handler and another review the API route. Check their findings, fix the bug, and run the relevant tests.

By default, Spackle shows a preview before asking you to approve an edit. Use `/status` to check your workspace and model, `/compact` to keep only questions and final answers, `/clear` to start over, and `/exit` to leave. Continue later with `spackle chat --model my-model --resume`.

## One task at a time

```sh
spackle ask --model my-model --read-only "Where does the app restore a session?"
spackle ask --model my-model --resume "Add a test for an expired cookie."
spackle ask --model my-model --read-only --json "Review the router for missing auth checks."
```

`--json` prints one object with `response`, `model`, `steps`, and `tools`. Each tool entry includes its name, call ID, duration, and error flag. Diagnostics go to stderr. Set `--max-steps` to cap model calls and `--timeout` to limit a turn in seconds.

## Sub-agents

`--subagents N` lets the model delegate up to N tasks per turn, from one to four. Delegation is off by default. Independent calls in the same batch run concurrently. Each worker starts with its own assignment and the project instructions. It can list, search, and read files. Only its report goes back to the parent.

Workers cannot edit files, run commands, approve restricted reads, or spawn more workers. Each gets up to eight steps and five minutes within the parent turn. Use `--subagent-model` to select another model on the same server. Use `--read-only` to restrict the parent too, or `--no-tools` for plain chat.

## Workspace settings

- Copy [the example config](config/example.toml) to `.spackle/config.toml`. Put instructions in `.spackle/instructions.md`. If absent, Spackle reads a regular `AGENTS.md` file of up to 64 KiB at the workspace root.
- Use `--profile fast`, `balanced`, or `deep` to switch generation settings. Private LAN connections require `--allow-private-lan`. Public connections require HTTPS and `--allow-public-endpoint`. Use `--api-key-env` to name an environment variable holding a bearer token.
- Spackle journals messages and tool results locally per workspace. Clearing a conversation resets what gets resumed. Older records stay on disk. Use `--no-journal` to skip saving a session.

File tools resolve paths inside the workspace. The agent must read an existing file before editing it. By default, Spackle asks before writes and denies commands it classifies as destructive or networked. Shell commands run with your user permissions. The command classifier is a heuristic and the workspace directory is not an OS sandbox. Use `--yes` only when you trust the task and repository.

## Development

The [project map](docs/architecture.md) traces a turn through the four Rust crates. The [benchmark](bench/README.md) includes 31 small tasks and 21 multi-file bug fixes.

```sh
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

For an offline build, run `cargo vendor --locked vendor` once while connected, then `cargo --config .cargo/offline.toml build --locked --release`.
