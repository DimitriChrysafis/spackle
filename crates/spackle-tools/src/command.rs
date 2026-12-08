//! `run_command`: run a shell command with the workspace as the working
//! directory. Output is capped, the process is bounded by a timeout, and
//! cancellation kills the process group.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use spackle_core::agent::{ToolDefinition, ToolError, ToolExecutor, ToolOutput};
use spackle_core::cancel::CancellationToken;
use spackle_core::message::ToolCall;

use crate::classify::{CommandClass, classify_command};
use crate::{ToolArgError, WorkspaceRoot, arg_u64, required_str};

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 900;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

pub struct RunCommand {
    root: WorkspaceRoot,
}

impl RunCommand {
    #[must_use]
    pub fn new(root: WorkspaceRoot) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn schema() -> ToolDefinition {
        ToolDefinition {
            name: "run_command".to_owned(),
            description: "Run a shell command with the workspace as the working \
                          directory (via `sh -c`). Returns exit code, stdout, and \
                          stderr; output is bounded. Read-only commands run \
                          freely; mutating, destructive, or networked commands \
                          need approval."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command line"},
                    "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 900,
                                        "description": "Kill the command after this long (default 120)"},
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }
}

fn class_tag(class: CommandClass) -> &'static str {
    match class {
        CommandClass::SafeRead => "read",
        CommandClass::Write => "command",
        CommandClass::Destructive => "command-destructive",
        CommandClass::Network => "command-network",
    }
}

struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self
            .0
            .and_then(|id| rustix::process::Pid::from_raw(id as i32))
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

fn clip_middle(text: &mut String, max_bytes: usize) {
    const MARKER: &str = "\n…[truncated by spackle]…\n";
    if text.len() <= max_bytes {
        return;
    }
    let keep = max_bytes.saturating_sub(MARKER.len());
    let mut head = keep / 2;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - (keep - keep / 2);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    text.replace_range(head..tail, MARKER);
}

#[async_trait]
impl ToolExecutor for RunCommand {
    fn name(&self) -> &str {
        "run_command"
    }

    fn read_only(&self) -> bool {
        false
    }

    fn requires_approval(&self, call: &ToolCall) -> bool {
        let command = crate::arg_str(&call.arguments, "command").unwrap_or("");
        classify_command(command) != CommandClass::SafeRead
    }

    fn describe(&self, call: &ToolCall) -> String {
        let command = crate::arg_str(&call.arguments, "command").unwrap_or("?");
        let class = classify_command(command);
        format!("{}:{command}", class_tag(class))
    }

    async fn execute(
        &self,
        call: &ToolCall,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let command =
            required_str(&call.arguments, "command").map_err(ToolArgError::into_failed)?;
        let timeout = Duration::from_secs(
            arg_u64(&call.arguments, "timeout_seconds")
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, MAX_TIMEOUT_SECS),
        );

        let mut shell = tokio::process::Command::new("sh");
        shell
            .arg("-c")
            .arg(command)
            .current_dir(self.root.as_path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        shell.process_group(0);
        let child = shell
            .spawn()
            .map_err(|err| ToolError::Failed(format!("cannot spawn `sh -c`: {err}")))?;
        let mut group = ProcessGroup(child.id());

        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        {
            let token = cancel.clone();
            let finished = finished.clone();
            tokio::task::spawn_blocking(move || {
                while !finished.load(Ordering::Acquire) {
                    if token.wait_timeout(Duration::from_millis(25)) {
                        let _ = cancel_tx.send(());
                        return;
                    }
                }
            });
        }
        struct MarkFinished(Arc<AtomicBool>);
        impl Drop for MarkFinished {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let _finished_guard = MarkFinished(finished);

        let output = tokio::select! {
            result = child.wait_with_output() => {
                result.map_err(|err| ToolError::Failed(format!("wait failed: {err}")))?
            }
            () = tokio::time::sleep(timeout) => {
                return Ok(ToolOutput {
                    text: format!(
                        "[killed: exceeded {timeout:?} timeout]\ncommand: {command}"
                    ),
                    is_error: true,
                });
            }
            _ = &mut cancel_rx => return Err(ToolError::Cancelled),
        };
        group.0 = None;
        let status = output.status;

        let mut text = String::new();
        let code = status.code().unwrap_or(-1);
        text.push_str(&format!("exit={code}\n"));
        if !output.stdout.is_empty() {
            text.push_str("--- stdout ---\n");
            text.push_str(&String::from_utf8_lossy(&output.stdout));
        }
        if !output.stderr.is_empty() {
            text.push_str("--- stderr ---\n");
            text.push_str(&String::from_utf8_lossy(&output.stderr));
        }
        clip_middle(&mut text, MAX_OUTPUT_BYTES);
        Ok(ToolOutput {
            text,
            is_error: !status.success(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_middle_respects_cap_and_char_boundaries() {
        for max in 40..60 {
            let mut text = format!("head{}tail", "€é🦀".repeat(40));
            clip_middle(&mut text, max);
            assert!(text.len() <= max, "{max}: {}", text.len());
            assert!(text.starts_with("head"), "{text}");
            assert!(text.ends_with("tail"), "{text}");
            assert!(text.contains("truncated"));
        }
    }
}
