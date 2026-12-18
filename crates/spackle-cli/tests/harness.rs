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
    std::fs::write(workspace.path().join("AGENTS.md"), "Run the unit tests.").unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let output = run(&workspace, &["ask","parent only","--yes","--no-journal","--subagents","2","--subagent-model","worker"],"", move |body| {
        let barrier = barrier.clone();
        async move {
            let messages = body["messages"].as_array().unwrap();
            assert!(messages[0]["content"].as_str().unwrap().contains("Run the unit tests."));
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

#[tokio::test]
async fn chat_resumes_complete_batches_and_clear_persists() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("app.ts"), "export const port = 80").unwrap();
    let output = run(
        &workspace,
        &["chat"],
        "one\ntwo\n/exit\n",
        |body| async move {
            let messages = body["messages"].as_array().unwrap();
            match messages.len() {
                2 => json!({"tool_calls":[
                    call("a","read_file",json!({"path":"app.ts"})),
                    call("b","list_files",json!({}))
                ]}),
                5 => json!({"content":"first"}),
                7 => {
                    assert_eq!(messages[5]["content"], "first");
                    assert_eq!(messages[6]["content"], "two");
                    json!({"content":"second"})
                }
                other => panic!("unexpected message count {other}"),
            }
        },
    )
    .await;
    assert_eq!(output, "first\nsecond\n");
    let next = run(
        &workspace,
        &["chat", "--resume"],
        "/status\nthree\n/compact\n/exit\n",
        |body| async move {
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 9);
            assert_eq!(messages[1]["content"], "one");
            assert_eq!(messages[2]["tool_calls"].as_array().unwrap().len(), 2);
            assert_eq!(messages[3]["tool_call_id"], "a");
            assert_eq!(messages[4]["tool_call_id"], "b");
            assert_eq!(messages[7]["content"], "second");
            assert_eq!(messages[8]["content"], "three");
            json!({"content":"third"})
        },
    )
    .await;
    assert_eq!(next, "third\n");
    let compacted = run(
        &workspace,
        &["chat", "--resume"],
        "summary\n/clear\n/exit\n",
        |body| async move {
            let messages = body["messages"].as_array().unwrap();
            let text: Vec<_> = messages[1..]
                .iter()
                .map(|msg| msg["content"].as_str().unwrap())
                .collect();
            assert_eq!(
                text,
                ["one", "first", "two", "second", "three", "third", "summary"]
            );
            json!({"content":"short"})
        },
    )
    .await;
    assert_eq!(compacted, "short\n");
    let fresh = run(
        &workspace,
        &["ask", "--resume", "four"],
        "",
        |body| async move {
            assert_eq!(body["messages"].as_array().unwrap().len(), 2);
            assert_eq!(body["messages"][1]["content"], "four");
            json!({"content":"new"})
        },
    )
    .await;
    assert_eq!(fresh, "new\n");
}

#[tokio::test]
async fn json_output_is_one_document_without_raw_tool_data() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("app.ts"), "private file content").unwrap();
    let output = run(&workspace, &["ask","--json","inspect"],"",|body| async move {
        if body["messages"].as_array().unwrap().len() == 2 {
            json!({"content":"inspecting","tool_calls":[call("r","read_file",json!({"path":"app.ts"}))]})
        } else {
            json!({"content":"done"})
        }
    }).await;
    let result: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(result["model"], "parent");
    assert_eq!(result["steps"], 2);
    assert_eq!(result["response"], "done");
    assert_eq!(result["tools"][0]["name"], "read_file");
    assert_eq!(result["tools"][0]["is_error"], false);
    assert!(!output.contains("app.ts"));
    assert!(!output.contains("private file content"));
}

#[tokio::test]
async fn chat_refreshes_the_delegation_budget_each_turn() {
    let workspace = tempfile::tempdir().unwrap();
    let output = run(
        &workspace,
        &[
            "chat",
            "--subagents",
            "1",
            "--subagent-model",
            "worker",
            "--no-journal",
        ],
        "one\ntwo\n",
        |body| async move {
            let messages = body["messages"].as_array().unwrap();
            if body["model"] == "worker" {
                assert_eq!(messages.len(), 2);
                return json!({"content":"report"});
            }
            let last = messages.last().unwrap();
            if last["role"] == "user" {
                json!({"tool_calls":[call("a","delegate",json!({"task":"review"}))]})
            } else {
                assert_eq!(last["content"], "report");
                json!({"content":"ok"})
            }
        },
    )
    .await;
    assert_eq!(output, "ok\nok\n");
}

#[tokio::test]
async fn model_discovery_selects_only_an_unambiguous_id() {
    use axum::routing::get;
    let workspace = tempfile::tempdir().unwrap();
    for ids in [vec![], vec!["org/project"], vec!["one", "two"]] {
        let data: Vec<_> = ids.iter().map(|id| json!({"id":id})).collect();
        let app = Router::new()
            .route(
                "/v1/models",
                get(move || async move { Json(json!({"data":data})) }),
            )
            .route(
                "/v1/chat/completions",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["model"], "org/project");
                    Json(
                        json!({"choices":[{"message":{"content":"found"},"finish_reason":"stop"}]}),
                    )
                }),
            );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let output = Command::new(env!("CARGO_BIN_EXE_spackle"))
            .current_dir(workspace.path())
            .env_clear()
            .env("HOME", workspace.path())
            .args([
                "ask",
                "--base-url",
                &url,
                "--no-journal",
                "--no-tools",
                "hello",
            ])
            .output()
            .await
            .unwrap();
        server.abort();
        assert_eq!(output.status.success(), ids.len() == 1);
        if ids.len() == 1 {
            assert_eq!(output.stdout, b"found\n");
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains("--model"));
        }
    }
}
