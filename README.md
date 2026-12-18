# Spackle

Spackle is a terminal coding harness written in Rust. Connect it to llama.cpp or an OpenAI-compatible server, point it at a project, and ask it to trace a bug, edit the code, or run tests.

## Getting started

From the repository root, install the CLI with Rust 1.89 and start a model server that supports streaming Chat Completions and tool calls. Spackle connects to `http://127.0.0.1:8080` by default.

```sh
cargo install --locked --path crates/spackle-cli
spackle doctor
spackle ask --model my-model "Trace the failing test and fix the parser"
spackle ask --model my-model --resume "Add a regression test for that input"
```

Replace `my-model` with the model ID served by your endpoint. Run Spackle inside your project or set `--workspace`. For a generic Chat Completions server, use `--api openai --base-url http://127.0.0.1:1234`. Spackle appends `/v1/chat/completions` to the base URL.

## Sub-agents

```sh
spackle ask --read-only --subagents 2 "Have one agent trace the save button and another check the API handler. Where can an update get lost?"
```

With `--subagents N`, the model can delegate up to N tasks per turn (1 to 4). Independent requests in one batch run concurrently. Each worker sees its assignment and project instructions in a fresh conversation. It can list files, search, and read ordinary files. Only its report goes back to the parent. The worker cannot run commands, edit files, approve restricted reads, or spawn more workers. Each worker gets up to eight steps and five minutes, subject to the parent's limits.

Workers use the same endpoint and model unless you set `--subagent-model`. Delegation is off by default. `--read-only` also restricts the parent to file inspection. `--no-tools` disables all tools.

## Workspace

Put model settings in [`.spackle/config.toml`](config/example.toml) and project instructions in `.spackle/instructions.md`. Use `--profile fast`, `balanced`, or `deep` to switch generation settings. Private LAN connections require `--allow-private-lan`. Public connections require HTTPS and `--allow-public-endpoint`. Use `--api-key-env` with the name of an environment variable for authentication.

File tools resolve paths inside the workspace. The agent must read an existing file before editing it. By default, Spackle prompts for writes and denies commands it classifies as destructive or networked. Shell commands run with your user permissions. The command classifier is a heuristic and the workspace directory is not an OS sandbox. Use `--yes` only when you trust the task and the repository.

## Development

```sh
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

For an offline build, run `cargo vendor --locked vendor` once while connected, then `cargo --config .cargo/offline.toml build --locked --release`.

The [benchmark](bench/README.md) includes 31 small tasks and 21 multi-file bug fixes.
