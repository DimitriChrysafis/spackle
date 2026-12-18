use std::io::Write;

use spackle_core::agent::{ApprovalDecision, ApprovalGate};
use spackle_core::config::agent::{ConfirmationMode, ConfirmationPolicy};
use spackle_core::message::ToolCall;

pub struct PolicyGate {
    pub policy: ConfirmationPolicy,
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
    fn decide_call(&self, call: &ToolCall, detail: &str) -> ApprovalDecision {
        let mut display = printable(detail);
        if !detail.starts_with("secret:") && self.mode_for(detail) == ConfirmationMode::Ask {
            display.push_str(&preview(call));
        }
        self.decide(&call.name, &display)
    }

    fn decide(&self, tool: &str, detail: &str) -> ApprovalDecision {
        match self.mode_for(detail) {
            ConfirmationMode::Allow => ApprovalDecision::Allow,
            ConfirmationMode::Deny => ApprovalDecision::Deny,
            ConfirmationMode::Ask => {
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

fn printable(text: &str) -> String {
    let mut result = String::new();
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            result.extend(ch.escape_debug());
        } else {
            result.push(ch);
        }
    }
    result
}

fn preview(call: &ToolCall) -> String {
    let mut output = String::new();
    let mut show = |prefix: &str, key: &str| {
        let text = call.arguments[key].as_str().unwrap_or_default();
        let mut lines = text.lines();
        for line in lines.by_ref().take(12) {
            let mut chars = line.chars();
            let part: String = chars.by_ref().take(160).collect();
            output.push_str(&format!("\n{prefix} {}", printable(&part)));
            if chars.next().is_some() {
                output.push('…');
            }
        }
        if lines.next().is_some() {
            output.push_str("\n  … (preview truncated)");
        }
    };
    match call.name.as_str() {
        "edit_file" => {
            show("-", "old_text");
            show("+", "new_text");
            if call.arguments["replace_all"] == true {
                output.push_str("\nReplace every match.");
            }
        }
        "write_file" => show("+", "content"),
        _ => {}
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn previews_are_bounded_and_escape_terminal_controls() {
        let mut call = ToolCall {
            id: "a".into(),
            name: "edit_file".into(),
            arguments: json!({"old_text":"x","new_text":"y\nz","replace_all":true}),
        };
        assert_eq!(preview(&call), "\n- x\n+ y\n+ z\nReplace every match.");
        call.name = "write_file".into();
        call.arguments =
            json!({"content":format!("\x1b[2J{}\n{}", "é".repeat(300), "a\n".repeat(20))});
        let text = preview(&call);
        assert!(!text.contains('\x1b'));
        assert!(text.contains('…'));
        assert!(text.ends_with("(preview truncated)"));
        assert_eq!(text.lines().count(), 14);
    }
}
