# How Spackle runs a turn

```text
spackle chat / ask
    |
    +-- load settings, workspace, instructions and optional history
    |
    +-- run_turn <---- model response over streaming HTTP
    |      |
    |      +-- final answer --------------------> terminal or JSON
    |      |
    |      +-- tool calls
    |            |-- read_file, list_files, grep
    |            |-- delegate -> child run_turn -> report
    |            |-- edit_file, write_file, run_command
    |            |
    |            +-- append results in call order, ask the model again
    |
    +-- save the turn to the workspace journal
```

## Where to change things

| Area | Entry points | Responsibility |
| --- | --- | --- |
| CLI | [main.rs](../crates/spackle-cli/src/main.rs), [conversation.rs](../crates/spackle-cli/src/conversation.rs) | Parse flags, select a model, build each turn's tools and handle chat commands. |
| Instructions | [config](../crates/spackle-core/src/config/mod.rs), [prompt.rs](../crates/spackle-core/src/prompt.rs), [base prompt](../prompts/coding-agent.md) | Merge settings, project instructions and environment details into a stable system prompt. |
| Agent loop | [agent.rs](../crates/spackle-core/src/agent.rs), [loopdetect.rs](../crates/spackle-core/src/loopdetect.rs) | Request the next step, retry transient failures, check repeated calls and execute tools. |
| Model server | [client.rs](../crates/spackle-llamacpp/src/client.rs), [transport.rs](../crates/spackle-llamacpp/src/transport.rs), [wire.rs](../crates/spackle-llamacpp/src/wire.rs) | Probe the endpoint, send Chat Completions requests and assemble streamed tool calls. |
| Tools | [registry](../crates/spackle-tools/src/lib.rs), [approval.rs](../crates/spackle-cli/src/approval.rs), [command.rs](../crates/spackle-tools/src/command.rs) | Resolve paths, track reads, request approvals and run shell commands. |
| Delegation | [delegate.rs](../crates/spackle-cli/src/delegate.rs) | Start a separate read-only turn for exploration or review. |
| History | [message.rs](../crates/spackle-core/src/message.rs), [session.rs](../crates/spackle-core/src/session.rs) | Keep tool calls paired with their results and restore completed turns. |
| Evaluation | [eval.rs](../crates/spackle-cli/src/eval.rs), [fixtures and results](../bench/README.md) | Copy each fixture, run the agent, check protected files and grade the result. |

## Two workers and one edit

Suppose the model asks one worker to trace a component and another to review its tests. Both calls can run at once. Each worker has a fresh transcript, a separate record of files read, and only three file inspection tools. When you pass `--delegate`, Spackle starts these tasks before calling the main model. It uses the same budget, cancellation signal and tool registry as model-requested assignments. The parent sees the report with source references and short excerpts. The worker keeps its own conversation. If a worker fails, the parent receives a tool error and can continue.

The parent receives both reports in request order, even when the second finishes first. It must read the component itself before editing it. Edits and commands run serially. A new user turn resets the read tracker and delegation limit. Cancelling the parent stops outstanding work.

## Reproducing a problem

Run `cargo test --locked -p spackle-cli --test harness` to exercise the CLI against a scripted local server. The [tests](../crates/spackle-cli/tests/harness.rs) cover concurrent workers, permissions, history and structured output. For errors in streamed responses, start with the [transport tests](../crates/spackle-llamacpp/tests/stream.rs). For path checks, file edits or command cleanup, run the [tool tests](../crates/spackle-tools/tests/tools.rs).
