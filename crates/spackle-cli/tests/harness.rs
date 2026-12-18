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

async fn invoke<F, Fut>(
    workspace: &tempfile::TempDir,
    args: &[&str],
    input: &str,
    respond: F,
) -> std::process::Output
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
    out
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
    let out = invoke(workspace, args, input, respond).await;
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
                    let report = messages[3]["content"].as_str().unwrap();
                    assert!(report.starts_with("entry report\n\nFiles read: [\"index.ts\"]"));
                    assert!(report.contains("1|export const answer = 42"));
                    assert!(!report.contains("hidden"));
                    assert!(messages[4]["content"].as_str().unwrap().starts_with("review report\n\nNo files opened"));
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
                assert!(last["content"].as_str().unwrap().starts_with("report"));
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

#[tokio::test]
async fn assigned_workers_run_before_the_first_parent_request_and_only_once() {
    let workspace = tempfile::tempdir().unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let output = run(
        &workspace,
        &[
            "chat",
            "--read-only",
            "--delegate",
            "slow",
            "--delegate",
            "quick",
            "--subagent-model",
            "worker",
            "--no-journal",
        ],
        "start\nfollow up\n",
        move |body| {
            let barrier = barrier.clone();
            async move {
                let messages = body["messages"].as_array().unwrap();
                assert!(!tools(&body).contains(&"delegate"));
                if body["model"] == "worker" {
                    assert_eq!(messages.len(), 2);
                    barrier.wait().await;
                    return match messages[1]["content"].as_str().unwrap() {
                        "slow" => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            json!({"content":"slow answer"})
                        }
                        "quick" => json!({"content":"quick answer"}),
                        _ => panic!("unexpected assignment"),
                    };
                }
                assert_eq!(messages[2]["tool_calls"].as_array().unwrap().len(), 2);
                for (index, word) in ["slow", "quick"].into_iter().enumerate() {
                    let tool = &messages[2]["tool_calls"][index];
                    assert_eq!(tool["function"]["name"], "delegate");
                    assert_eq!(messages[index + 3]["tool_call_id"], tool["id"]);
                    assert!(
                        messages[index + 3]["content"]
                            .as_str()
                            .unwrap()
                            .starts_with(word)
                    );
                }
                match messages.len() {
                    5 => json!({"content":"both done"}),
                    7 => json!({"content":"followed up"}),
                    _ => panic!("unexpected parent transcript"),
                }
            }
        },
    )
    .await;
    assert_eq!(output, "both done\nfollowed up\n");
}

#[tokio::test]
async fn explicit_tasks_share_the_limit_and_isolate_worker_failures() {
    let workspace = tempfile::tempdir().unwrap();
    let result=run(&workspace,&["ask","--subagent-model","worker","--delegate","broken","--subagents","2","--no-journal","--json","inspect"],"",|body|async move {
        let messages=body["messages"].as_array().unwrap();
        if body["model"]=="worker" {
            return match messages[1]["content"].as_str().unwrap(){
                "broken"=>json!({"content":""}),
                "good"=>json!({"content":"success"}),
                _=>panic!("exceeded budget")
            };
        }
        if messages.len()==4 {
            assert!(tools(&body).contains(&"delegate"));
            assert!(messages[3]["content"].as_str().unwrap().contains("failed"));
            json!({"tool_calls":[call("b","delegate",json!({"task":"good"})),call("c","delegate",json!({"task":"extra"}))]})
        } else {
            assert!(messages[5]["content"].as_str().unwrap().starts_with("success"));
            assert!(messages[6]["content"].as_str().unwrap().contains("limit reached"));
            json!({"content":"done"})
        }
    }).await;
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["response"], "done");
    assert_eq!(result["tools"][0]["is_error"], true);
    assert_eq!(result["tools"][1]["is_error"], false);
    assert_eq!(result["tools"][2]["is_error"], true);
}

#[test]
fn bad_assignments_fail_before_sending_any_requests() {
    for args in [
        vec!["--subagents", "1", "--delegate", "one", "--delegate", "two"],
        vec!["--delegate", "   "],
        vec!["--delegate", "one", "--no-tools"],
        vec!["--subagent-model", "worker"],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_spackle"))
            .args(["ask", "read"])
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--delegate"));
    }
}

#[tokio::test]
async fn require_edit_recovers_from_a_proposed_diff_and_only_prints_verified_output() {
    let workspace = tempfile::tempdir().unwrap();
    let output=run(&workspace,&["ask","--require-edit","--yes","--no-journal","implement"],"",|body| async move {
        let messages=body["messages"].as_array().unwrap();
        if messages.len()==4 {
            assert_eq!(messages[3]["tool_call_id"],"edit");
            assert!(body.get("tool_choice").is_none());
            return json!({"content":"created"});
        }
        if messages[0]["content"].as_str().unwrap().contains("last response stopped") {
            assert_eq!(body["tool_choice"],"required");
            json!({"tool_calls":[call("edit","write_file",json!({"path":"file.txt","content":"yes"}))]})
        } else {
            json!({"content":"a proposal"})
        }
    }).await;
    assert_eq!(output, "created\n");
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("file.txt")).unwrap(),
        "yes"
    );
}

#[tokio::test]
async fn final_check_runs_independently_and_controls_exit_status() {
    let workspace = tempfile::tempdir().unwrap();
    let result=run(&workspace,&["ask","--require-edit","--yes","--json","--check","grep -q verified file.txt","make the file"],"",|body| async move {
        if body["messages"].as_array().unwrap().len()==2 {
            json!({"tool_calls":[call("w","write_file",json!({"path":"file.txt","content":"verified\n"}))]})
        } else {
            json!({"content":"wrote file"})
        }
    }).await;
    let object: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(object["tools"][1]["name"], "run_command");
    assert_eq!(object["tools"][1]["is_error"], false);
    let output = invoke(
        &workspace,
        &["ask", "--yes", "--json", "--check", "exit 19", "check it"],
        "",
        |_| async { json!({"content":"all good"}) },
    )
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("exit=19"));
    let resumed = run(
        &workspace,
        &["ask", "--resume", "continue"],
        "",
        |body| async move {
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(
                messages[4]["tool_calls"][0]["function"]["name"],
                "run_command"
            );
            assert_eq!(messages[5]["role"], "tool");
            assert_eq!(messages[6]["content"], "wrote file");
            assert_eq!(messages[7]["content"], "continue");
            json!({"content":"resumed"})
        },
    )
    .await;
    assert_eq!(resumed, "resumed\n");
}

#[tokio::test]
async fn final_check_cannot_take_approval_from_a_pipe() {
    let workspace = tempfile::tempdir().unwrap();
    let output = invoke(
        &workspace,
        &["ask", "--check", "touch unexpected", "check"],
        "yes\n",
        |_| async { json!({"content":"all good"}) },
    )
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("denied"));
    assert!(!workspace.path().join("unexpected").exists());
}

#[tokio::test]
async fn turn_timeout_interrupts_stalled_assigned_workers() {
    let workspace = tempfile::tempdir().unwrap();
    let output = invoke(
        &workspace,
        &[
            "ask",
            "--timeout",
            "1",
            "--delegate",
            "stalled",
            "--delegate",
            "fast",
            "review",
        ],
        "",
        |body| async move {
            if body["messages"][1]["content"] == "stalled" {
                std::future::pending::<()>().await;
            }
            json!({"content":"report"})
        },
    )
    .await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("time budget"), "{stderr}");
    assert!(stderr.contains("completed in"), "{stderr}");
}
