# Using Spackle

## Start a session

Install the CLI from this repository with Rust 1.89. Start a model server that supports streaming Chat Completions and tool calls. The default address is `http://127.0.0.1:8080`.

```sh
cargo install --locked --path crates/spackle-cli
spackle doctor
spackle chat --model my-model --subagents 2
```

Spackle picks the only model on a single-model server. Otherwise use the model ID listed by `doctor`. Pass `doctor --json` for the full probe. Run Spackle in the project you want to work on or pass `--workspace`. For LM Studio or another OpenAI-compatible server, add `--api openai --base-url http://127.0.0.1:1234`. The base URL can include a trailing `/v1`.

Try a task that spans the UI and the backend.

> The save button sometimes sends two requests. Have one agent trace the click handler and another review the API route. Check their findings, fix the bug, and run the relevant tests.

By default, Spackle shows a preview before asking you to approve an edit. Use `/status` to check your workspace and model, `/compact` to keep only questions and final answers, `/clear` to start over, and `/exit` to leave. Continue later with `spackle chat --model my-model --resume`.

## One task at a time

```sh
spackle ask --model my-model --read-only "Where does the app restore a session?"
spackle ask --model my-model --resume "Add a test for an expired cookie."
spackle ask --model my-model --read-only --json "Review the router for missing auth checks."
```

`--json` prints one object with `response`, `model`, `steps`, and `tools`. Each tool entry includes its name, call ID, duration, and error flag. Diagnostics go to stderr. Use `--max-steps` to limit model calls and `--timeout` to limit a turn in seconds.

## Verify a change

```sh
spackle ask --require-edit --check "npm test" \
  --delegate "Trace the save button click handler" \
  --delegate "Find the tests for submitting a form twice" \
  "Disable Save while a request is pending."
```

- `--require-edit` requires a successful `edit_file` or `write_file` call. If the model only suggests a patch, Spackle gives it one more chance within the step budget. A denied edit does not trigger that retry.
- `--check` runs your command in the workspace after the model finishes. It follows the normal approval policy. A denied, failed, or timed-out check makes Spackle exit with an error. File changes remain on disk for inspection.
- Both flags hold the final answer until the requested conditions pass. With piped input, Spackle denies actions that need approval. In a trusted environment, `--yes` approves all tool actions, including those requested by the model.

## Sub-agents

`--subagents N` lets the model delegate up to N tasks per turn, from one to four. Delegation is off by default. Independent calls in the same batch run concurrently. Each worker starts with its own assignment and the project instructions. It can list, search, and read files. The parent gets each report, the paths the worker read and up to 2 KiB of short source excerpts. The parent still has to read any file it wants to edit.

To assign tasks directly, repeat `--delegate`. The workers run in parallel before the first parent response. The assignments count toward `--subagents` if you also set a limit. In chat they run once.

```sh
spackle ask --read-only \
  --delegate "Trace the save button in src/Editor.tsx" \
  --delegate "Review the update handler in src/api.ts" \
  "Where can the same update be submitted twice?"
```

Workers cannot edit files, run commands, approve restricted reads, or spawn more workers. Each gets up to eight steps and five minutes within the parent turn. Use `--subagent-model` to select another model on the same server. Use `--read-only` to restrict the parent too, or `--no-tools` for plain chat.

## Workspace settings

- Copy [the example config](../config/example.toml) to `.spackle/config.toml`. Put instructions in `.spackle/instructions.md`. If absent, Spackle reads a regular `AGENTS.md` file of up to 64 KiB at the workspace root.
- Use `--profile fast`, `balanced`, or `deep` to switch generation settings. Private LAN connections require `--allow-private-lan`. Public connections require HTTPS and `--allow-public-endpoint`. Use `--api-key-env` to name an environment variable holding a bearer token.
- Spackle journals messages and tool results locally per workspace. Clearing a conversation resets what gets resumed. Older records stay on disk. If an interrupted write leaves an incomplete last record, Spackle saves the fragment in a separate `.partial` file on the next write. Use `--no-journal` to skip saving a session.

File tools resolve paths inside the workspace. The agent must read an existing file before editing it. By default, Spackle asks before writes and denies commands it classifies as destructive or networked. Shell commands run with your user permissions. The command classifier is a heuristic and the workspace directory is not an OS sandbox. Use `--yes` only when you trust the task and repository.

## Development

The [project map](architecture.md) traces a turn through the four Rust crates. The [benchmark](../bench/README.md) includes 31 small tasks and 21 multi-file bug fixes.

```sh
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

For an offline build, run `cargo vendor --locked vendor` once while connected, then `cargo --config .cargo/offline.toml build --locked --release`.
