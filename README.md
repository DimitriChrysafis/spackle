# Spackle

A terminal coding harness in Rust for llama.cpp and OpenAI-compatible servers. Trace bugs, review edits, and run tests in one session.

Start your model server and install from this repo with Rust 1.89.

```sh
cargo install --locked --path crates/spackle-cli
spackle doctor
spackle chat --subagents 2
```

Run `chat` in your project. If `doctor` lists several models, add `--model <id>`. Sub-agents can read and search in parallel. The main agent asks before editing. Shell commands run with your permissions.

[Usage](docs/usage.md) · [Configuration](config/example.toml) · [Architecture](docs/architecture.md) · [Benchmarks](bench/README.md)
