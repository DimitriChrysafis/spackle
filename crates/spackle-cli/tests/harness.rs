use std::future::Future;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Barrier;

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})
}

fn tools(request: &Value) -> Vec<&str> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect()
}

async fn run<F, Fut>(
    workspace: &tempfile::TempDir,
    args: &[&str],
    input: &str,
    respond: F,
) -> String
where
    F: Fn(Value) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Value> + Send,
{
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let response = respond(body);
            async move {
                let delta = response.await;
                let finish = if delta.get("tool_calls").is_some() {
                    "tool_calls"
                } else {
                    "stop"
                };
                let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                )
            }
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let mut child = Command::new(env!("CARGO_BIN_EXE_spackle"))
        .current_dir(workspace.path())
        .env_clear()
        .env("HOME", workspace.path())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .args(args)
        .args([
            "--base-url",
            &endpoint,
            "--api",
            "openai",
            "--model",
            "parent",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .await
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(12), child.wait_with_output())
        .await
        .expect("stalled CLI")
        .unwrap();
    server.abort();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test]
async fn parallel_delegates_use_separate_histories_and_return_in_order() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("index.ts"),
        "export const answer = 42",
    )
    .unwrap();
    std::fs::write(workspace.path().join(".env"), "hidden").unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let output = run(&workspace, &["ask","parent only","--yes","--no-journal","--subagents","2","--subagent-model","worker"],"", move |body| {
        let barrier = barrier.clone();
        async move {
            let messages = body["messages"].as_array().unwrap();
            let prompt = messages[1]["content"].as_str().unwrap();
            match (prompt, messages.len()) {
                ("parent only",2) => {
                    assert!(tools(&body).contains(&"delegate"));
                    json!({"tool_calls":[
                        call("a","delegate",json!({"task":"find the entry"})),
                        call("b","delegate",json!({"role":"review","task":"check tests"})),
                        call("c","delegate",json!({"task":"over budget"}))
                    ]})
                }
                ("parent only",6) => {
                    assert_eq!(messages[3]["tool_call_id"],"a");
                    assert_eq!(messages[3]["content"],"entry report");
                    assert_eq!(messages[4]["content"],"review report");
                    assert!(messages[5]["content"].as_str().unwrap().contains("limit reached"));
                    json!({"tool_calls":[call("d","edit_file",json!({"path":"index.ts","old_text":"42","new_text":"7"}))]})
                }
                ("parent only",8) => {
                    assert!(messages[7]["content"].as_str().unwrap().contains("read_file"));
                    json!({"content":"parent result"})
                }
                ("find the entry" | "check tests",2) => {
                    assert_eq!(body["model"],"worker");
                    assert_eq!(tools(&body),["grep","list_files","read_file"]);
                    assert!(!body.to_string().contains("parent only"));
                    barrier.wait().await;
                    if prompt=="check tests" {
                        return json!({"content":"review report"});
                    }
                    json!({"tool_calls":[
                        call("r","read_file",json!({"path":"index.ts"})),
                        call("s","read_file",json!({"path":".env"})),
                        call("w","write_file",json!({"path":"bad","content":"bad"})),
                        call("x","run_command",json!({"command":"touch bad"})),
                        call("y","delegate",json!({"task":"again"}))
                    ]})
                }
                ("find the entry",8) => {
                    assert!(messages[3]["content"].as_str().unwrap().contains("answer = 42"));
                    assert!(messages[4]["content"].as_str().unwrap().contains("denied"));
                    assert!(!body.to_string().contains("hidden"));
                    for msg in &messages[5..] {
                        assert!(msg["content"].as_str().unwrap().contains("unknown tool"));
                    }
                    json!({"content":"entry report"})
                }
                other => panic!("unexpected request: {other:?}"),
            }
        }
    }).await;
    assert_eq!(output.trim(), "parent result");
    assert!(!workspace.path().join("bad").exists());
}

#[tokio::test]
async fn read_only_mode_rejects_unadvertised_tools() {
    let workspace = tempfile::tempdir().unwrap();
    let output = run(
        &workspace,
        &["ask", "inspect", "--no-journal", "--read-only"],
        "",
        |body| async move {
            assert_eq!(tools(&body), ["grep", "list_files", "read_file"]);
            if body["messages"].as_array().unwrap().len() == 2 {
                json!({"tool_calls":[call("cmd","run_command",json!({"command":"pwd"}))]})
            } else {
                assert!(
                    body["messages"][3]["content"]
                        .as_str()
                        .unwrap()
                        .contains("unknown tool")
                );
                json!({"content":"read only"})
            }
        },
    )
    .await;
    assert_eq!(output.trim(), "read only");
}
