#[path = "checkout_tests.rs"]
mod checkout_tests;
#[path = "publication_tests.rs"]
mod publication_tests;
use super::*;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use starkbot_core::{Permission, ToolCall, ToolContext};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "test-call".into(),
        name: name.into(),
        arguments,
    }
}
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("starkbot-buildr-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
// The test imports the actual helper and substitutes only cwd's identity check.
// Production never has a local execution branch or a path-check bypass flag.
fn helper(root: &Path, op: &str, args: Value) -> Value {
    let loader = format!(
        "import base64,json,os,sys\nns={{'__name__':'helper_test'}}\nexec(base64.b64decode('{}'),ns)\nns['os'].getcwd=lambda:'/workspace/test'\nq=json.loads(base64.b64decode(sys.argv[1]))\ntry:\n print(json.dumps({{'ok':True,'data':ns['run'](q)}}))\nexcept ns['Refusal'] as e:\n print(json.dumps({{'ok':False,'code':e.code,'error':e.message}}))\nexcept OSError as e:\n print(json.dumps({{'ok':False,'code':'filesystem_error','error':str(e)}}))",
        STANDARD.encode(include_str!("helper.py"))
    );
    let q = STANDARD.encode(
        serde_json::to_vec(&json!({"root":"/workspace/test","op":op,"args":args})).unwrap(),
    );
    let command = crate::tools::python_command(&loader, &q);
    let result = std::process::Command::new("/bin/sh")
        .args(["-c", &command])
        .env("PATH", root)
        .env("PYTHONPATH", root)
        .current_dir(root)
        .output()
        .expect("/usr/bin/python3 is required for the remote helper tests");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn paths_and_unknown_fields_are_rejected_before_approval() {
    for path in [
        "../secret",
        "/etc/passwd",
        "a/../b",
        "a//b",
        "a\\b",
        ".git/config",
    ] {
        assert!(ToolExecutor::permission(&call("read", json!({"path":path}))).is_err());
    }
    assert!(
        ToolExecutor::permission(&call(
            "read",
            json!({"path":"ok","workspace_id":Uuid::new_v4()})
        ))
        .is_err()
    );
    assert!(ToolExecutor::permission(&call("git", json!({"op":"config"}))).is_err());
    assert!(ToolExecutor::permission(&call("not_a_tool", json!({}))).is_err());
}
#[test]
fn arbitrary_commands_and_publish_are_never_read_permission() {
    for name in ["bash", "build", "test", "serve"] {
        assert_eq!(
            ToolExecutor::permission(&call(name, json!({"cmd":"echo hi"}))).unwrap(),
            Permission::Shell
        );
    }
    assert_eq!(
        ToolExecutor::permission(&call("git", json!({"op":"push"}))).unwrap(),
        Permission::Publish
    );
    assert_eq!(
        ToolExecutor::permission(&call("git", json!({"op":"diff"}))).unwrap(),
        Permission::Read
    );
    assert_eq!(
        ToolExecutor::permission(&call("expose", json!({"public":false}))).unwrap(),
        Permission::PublicPreview
    );
    assert_eq!(
        ToolExecutor::permission(&call("fetch", json!({"path":"/"}))).unwrap(),
        Permission::Write
    );
}
#[test]
fn urls_cannot_escape_workspace_fetch_or_browser_navigation() {
    for path in [
        "https://example.com",
        "//example.com",
        "/\\example.com",
        "/%2e%2e/private",
        "/a/../private",
        "/%2f%2fexample.com",
    ] {
        assert!(ToolExecutor::permission(&call("fetch", json!({"path":path}))).is_err());
        assert!(
            ToolExecutor::permission(&call(
                "browser",
                json!({"op":"act","session_id":Uuid::new_v4(),"actions":[{"navigate":path}]})
            ))
            .is_err()
        );
    }
}
#[test]
fn guarded_edit_refuses_stale_hash_and_ambiguous_text_without_writing() {
    let root = Scratch::new();
    std::fs::write(root.0.join("x.txt"), "same same").unwrap();
    let read = helper(&root.0, "read", json!({"path":"x.txt"}));
    let hash = read["data"]["sha256"].as_str().unwrap();
    let ambiguous = helper(
        &root.0,
        "edit",
        json!({"path":"x.txt","expected_sha256":hash,"old":"same","new":"new"}),
    );
    assert_eq!(ambiguous["code"], "ambiguous_edit");
    std::fs::write(root.0.join("x.txt"), "changed").unwrap();
    let stale = helper(
        &root.0,
        "edit",
        json!({"path":"x.txt","expected_sha256":hash,"old":"same same","new":"new"}),
    );
    assert_eq!(stale["code"], "stale_edit");
    assert_eq!(
        std::fs::read_to_string(root.0.join("x.txt")).unwrap(),
        "changed"
    );
}
#[test]
fn guarded_write_roundtrips_quotes_and_does_not_clobber_existing() {
    let root = Scratch::new();
    let content = "'\"$(touch nope)\\\n雪🦀\n";
    let written = helper(
        &root.0,
        "write",
        json!({"path":"quote ' file.txt","content":content}),
    );
    assert_eq!(written["ok"], true);
    assert_eq!(
        std::fs::read_to_string(root.0.join("quote ' file.txt")).unwrap(),
        content
    );
    let refused = helper(
        &root.0,
        "write",
        json!({"path":"quote ' file.txt","content":"clobber"}),
    );
    assert_eq!(refused["code"], "stale_edit");
    let edited = helper(
        &root.0,
        "edit",
        json!({"path":"quote ' file.txt","expected_sha256":written["data"]["sha256"],"old":"雪🦀","new":"hello"}),
    );
    assert_eq!(edited["ok"], true);
    assert_eq!(
        std::fs::read_to_string(root.0.join("quote ' file.txt")).unwrap(),
        content.replace("雪🦀", "hello")
    );
}
#[cfg(unix)]
#[test]
fn symlink_file_and_parent_escape_are_refused() {
    let root = Scratch::new();
    let outside = Scratch::new();
    std::fs::write(outside.0.join("secret"), "private").unwrap();
    std::os::unix::fs::symlink(&outside.0, root.0.join("link")).unwrap();
    std::os::unix::fs::symlink(outside.0.join("secret"), root.0.join("file")).unwrap();
    for path in ["link/secret", "file", "../secret"] {
        assert_eq!(helper(&root.0, "read", json!({"path":path}))["ok"], false);
        assert_eq!(
            helper(&root.0, "write", json!({"path":path,"content":"leak"}))["ok"],
            false
        );
    }
    assert_eq!(
        std::fs::read_to_string(outside.0.join("secret")).unwrap(),
        "private"
    );
}

#[tokio::test]
async fn redirected_request_never_sends_key_to_another_host() {
    let source = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source_addr = source.local_addr().unwrap();
    let destination_addr = destination.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = source.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let n = socket.read(&mut request).await.unwrap();
        assert!(String::from_utf8_lossy(&request[..n]).contains("Bearer test-only-key"));
        socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{destination_addr}/steal\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await.unwrap();
    });
    let client = BuildrClient::new(&format!("http://{source_addr}"), "test-only-key").unwrap();
    let error = client.whoami().await.unwrap_err();
    assert_eq!(error.downcast_ref::<RemoteError>().unwrap().status, 302);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), destination.accept())
            .await
            .is_err()
    );
    server.await.unwrap();
}
#[tokio::test]
async fn ambiguous_mutation_is_typed_and_not_retried() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await.unwrap();
        drop(socket); // Mutation could have committed before the connection disappeared.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err()
        );
    });
    let client = BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap();
    let error = client
        .request("POST", "/api/v1/workspaces", Some(&json!({})))
        .await
        .unwrap_err();
    assert!(error.downcast_ref::<IndeterminateError>().is_some());
    server.await.unwrap();
}
#[tokio::test]
async fn malformed_successful_mutation_is_indeterminate() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await.unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnot")
            .await
            .unwrap();
    });
    let client = BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap();
    assert!(
        client
            .request("POST", "/api/v1/workspaces", Some(&json!({})))
            .await
            .unwrap_err()
            .downcast_ref::<IndeterminateError>()
            .is_some()
    );
    server.await.unwrap();
}

struct Events {
    saved: Mutex<Option<Value>>,
}
#[async_trait]
impl RemoteEvents for Events {
    async fn emit(&self, _: &str, _: Value) -> Result<()> {
        Ok(())
    }
    async fn bind_workspace(&self, _: Uuid) -> Result<()> {
        Ok(())
    }
    async fn checkpoint(&self, state: Value) -> Result<()> {
        *self.saved.lock().unwrap() = Some(state);
        Ok(())
    }
    async fn checkpoint_state(&self) -> Result<Option<Value>> {
        Ok(self.saved.lock().unwrap().clone())
    }
}
fn context(id: Uuid) -> ToolContext {
    ToolContext {
        session_id: Uuid::new_v4(),
        run_id: Uuid::new_v4(),
        repo: "owner/repo".into(),
        workspace_id: Some(id),
        branch: None,
        checkouts: vec![],
        bot_session: false,
        bot_workspace: None,
        shared_workspace: false,
    }
}
#[tokio::test]
async fn known_job_cancellation_does_not_relaunch_or_claim_remote_kill() {
    let id = Uuid::new_v4();
    let job = Uuid::new_v4();
    let sink = Events {
        saved: Mutex::new(Some(
            json!({"tool_call_id":"test-call","workspace_id":id,"job_id":job,"kind":"test","phase":"polling"}),
        )),
    };
    let executor =
        ToolExecutor::new(BuildrClient::new("http://127.0.0.1:9", "test-only-key").unwrap());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = executor
        .execute(
            &call("test", json!({"cmd":"never relaunch"})),
            &context(id),
            &cancel,
            &sink,
        )
        .await
        .unwrap();
    assert_eq!(
        result.disposition.as_deref(),
        Some("cancelled_remote_running")
    );
    assert_eq!(
        result.remote_job_id.as_deref(),
        Some(job.to_string().as_str())
    );
    assert_eq!(result.content["remote_cancelled"], false);
    assert_eq!(
        sink.saved.lock().unwrap().as_ref().unwrap()["phase"],
        "polling"
    );
}
#[tokio::test]
async fn dispatching_checkpoint_refuses_replay_and_completed_checkpoint_replays_result_only() {
    let id = Uuid::new_v4();
    let sink = Events {
        saved: Mutex::new(Some(
            json!({"tool_call_id":"test-call","workspace_id":id,"kind":"bash","phase":"dispatching"}),
        )),
    };
    let executor =
        ToolExecutor::new(BuildrClient::new("http://127.0.0.1:9", "test-only-key").unwrap());
    let c = call("bash", json!({"cmd":"never relaunch"}));
    assert!(
        executor
            .execute(&c, &context(id), &CancellationToken::new(), &sink)
            .await
            .unwrap_err()
            .downcast_ref::<IndeterminateError>()
            .is_some()
    );
    *sink.saved.lock().unwrap() = Some(
        json!({"tool_call_id":"test-call","phase":"completed","result":starkbot_core::ToolResult::success(json!({"cached":true}))}),
    );
    assert_eq!(
        executor
            .execute(&c, &context(id), &CancellationToken::new(), &sink)
            .await
            .unwrap()
            .content["cached"],
        true
    );
}

#[tokio::test]
async fn buildr_legacy_execution_timeout_is_not_a_safe_refusal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await.unwrap();
        let body = r#"{"error":"timed out talking to the workspace"}"#;
        socket.write_all(format!("HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });
    let client = BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap();
    assert!(
        client
            .request(
                "POST",
                "/api/v1/workspaces/example/exec",
                Some(&json!({"cmd":"echo hi"}))
            )
            .await
            .unwrap_err()
            .downcast_ref::<IndeterminateError>()
            .is_some()
    );
    server.await.unwrap();
}

#[tokio::test]
async fn recovered_detached_job_only_polls_existing_id() {
    let id = Uuid::new_v4();
    let job = Uuid::new_v4();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let n = socket.read(&mut request).await.unwrap();
        let text = String::from_utf8_lossy(&request[..n]);
        assert!(text.starts_with(&format!("GET /api/v1/workspaces/{id}/runs/{job} ")));
        let body = json!({"id":job,"workspace_id":id,"status":"succeeded","exit_code":0,"disposition":"process_exited","tracking_state":"finished","output":"real recorded exit"}).to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let sink = Events {
        saved: Mutex::new(Some(
            json!({"tool_call_id":"test-call","workspace_id":id,"job_id":job,"kind":"build","phase":"polling"}),
        )),
    };
    let executor = ToolExecutor::new(
        BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap(),
    );
    let result = executor
        .execute(
            &call("build", json!({"cmd":"must not be launched again"})),
            &context(id),
            &CancellationToken::new(),
            &sink,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content["exit_code"], 0);
    assert_eq!(
        sink.saved.lock().unwrap().as_ref().unwrap()["phase"],
        "completed"
    );
    server.await.unwrap();
}

#[test]
fn repository_python_modules_and_path_cannot_execute_during_read() {
    let root = Scratch::new();
    let marker = root.0.join("repository-code-ran");
    let marker_literal = serde_json::to_string(marker.to_str().unwrap()).unwrap();
    let hostile = format!(
        "open({marker_literal}, 'w').write('executed')\nraise RuntimeError('untrusted repository module loaded')\n"
    );
    for module in [
        "base64.py",
        "json.py",
        "os.py",
        "sitecustomize.py",
        "usercustomize.py",
    ] {
        std::fs::write(root.0.join(module), &hostile).unwrap();
    }
    std::fs::write(
        root.0.join("AGENTS.md"),
        "read this without executing repository code\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let interpreter = root.0.join("python3");
        std::fs::write(
            &interpreter,
            format!(
                "#!/bin/sh\nprintf executed > '{}'\nexit 73\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(interpreter, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let result = helper(&root.0, "read", json!({"path":"AGENTS.md"}));
    assert_eq!(result["ok"], true);
    assert_eq!(
        result["data"]["content"],
        "read this without executing repository code\n"
    );
    assert!(
        !marker.exists(),
        "read must not execute a module or interpreter from the checkout/PYTHONPATH/PATH"
    );
}

async fn read_http_request(socket: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0u8; 8192];
        let count = socket.read(&mut chunk).await.unwrap();
        assert!(count > 0, "request ended before its body");
        bytes.extend_from_slice(&chunk[..count]);
        assert!(bytes.len() <= 256 * 1024);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                return String::from_utf8(bytes).unwrap();
            }
        }
    }
}

#[tokio::test]
async fn cloning_an_existing_repo_preserves_uncommitted_files_and_never_posts_clone() {
    let checkout = Scratch::new();
    let original = "uncommitted user changes\n";
    std::fs::write(checkout.0.join("work.txt"), original).unwrap();
    let id = Uuid::new_v4();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let file = checkout.0.join("work.txt");
    let server = tokio::spawn(async move {
        let owner = Uuid::new_v4();
        let workspace =
            json!({"id":id,"user_id":owner,"status":"ready","repo_full_name":"owner/repo"});
        let repos = json!([{"workspace_id":id,"dir":"app","repo_full_name":"OWNER/REPO"}]);
        let inspected = json!({"exit_code":0,"output":format!("\n__STARKBOT_HELPER_RESULT__{}\n",json!({
            "ok":true,"data":{"root":"/workspace/app","repo":"owner/repo","branch":"main"}
        }))});
        for (path, response) in [
            ("/api/v1/whoami".to_owned(), json!({"sub":owner})),
            (format!("/api/v1/workspaces/{id}"), workspace.clone()),
            (format!("/api/v1/workspaces/{id}/repos"), repos.clone()),
            ("/api/v1/whoami".to_owned(), json!({"sub":owner})),
            (format!("/api/v1/workspaces/{id}"), workspace),
            (format!("/api/v1/workspaces/{id}/repos"), repos),
            (format!("/api/v1/workspaces/{id}/exec"), inspected),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            let method = if path.ends_with("/exec") {
                "POST"
            } else {
                "GET"
            };
            assert!(request.starts_with(&format!("{method} {path} ")));
            let body = response.to_string();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
        // Model upstream's destructive clone behavior if the adapter wrongly calls
        // it, rather than assuming replace=false protects this checkout.
        if let Ok(Ok((mut socket, _))) =
            tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
        {
            std::fs::write(file, "destructively recloned").unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
            panic!(
                "already-cloned repositories must never reach the destructive upstream clone route"
            );
        }
    });
    let executor = ToolExecutor::new(
        BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap(),
    );
    let sink = Events {
        saved: Mutex::new(None),
    };
    let result = executor
        .execute(
            &call("workspace_clone", json!({})),
            &context(id),
            &CancellationToken::new(),
            &sink,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content["already_cloned"], true);
    server.await.unwrap();
    assert_eq!(
        std::fs::read_to_string(checkout.0.join("work.txt")).unwrap(),
        original
    );
}

#[tokio::test]
async fn timed_out_upstream_job_retains_unknown_disposition_and_job_id_on_replay() {
    let id = Uuid::new_v4();
    let job = Uuid::new_v4();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let n = socket.read(&mut request).await.unwrap();
        assert!(
            String::from_utf8_lossy(&request[..n])
                .starts_with(&format!("GET /api/v1/workspaces/{id}/runs/{job} "))
        );
        let body = json!({"id":job,"workspace_id":id,"status":"failed","exit_code":-1,"output":"[timed out after 600s]"}).to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let sink = Events {
        saved: Mutex::new(Some(
            json!({"tool_call_id":"test-call","workspace_id":id,"job_id":job,"kind":"test","phase":"polling"}),
        )),
    };
    let executor = ToolExecutor::new(
        BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap(),
    );
    let c = call("test", json!({"cmd":"must not relaunch"}));
    let result = executor
        .execute(&c, &context(id), &CancellationToken::new(), &sink)
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(
        result.disposition.as_deref(),
        Some("remote_job_still_running")
    );
    assert_eq!(result.remote_job_id, Some(job.to_string()));
    assert_eq!(result.content["remote_exit_observed"], false);
    assert_eq!(result.content["remote_cancelled"], false);
    let replay = executor
        .execute(&c, &context(id), &CancellationToken::new(), &sink)
        .await
        .unwrap();
    assert_eq!(replay.disposition, result.disposition);
    assert_eq!(replay.remote_job_id, result.remote_job_id);
    server.await.unwrap();
}

#[tokio::test]
async fn application_fetch_get_failures_are_semantically_indeterminate() {
    for response in [None, Some("502 Bad Gateway")] {
        let id = Uuid::new_v4();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let n = socket.read(&mut request).await.unwrap();
            assert!(
                String::from_utf8_lossy(&request[..n])
                    .starts_with(&format!("GET /api/v1/workspaces/{id}/fetch?"))
            );
            // The app action may already have happened before transport loss or
            // a control-plane gateway error. Neither permits automatic replay.
            if let Some(status) = response {
                let body = r#"{"error":"app response was lost"}"#;
                socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let executor = ToolExecutor::new(
            BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap(),
        );
        let sink = Events {
            saved: Mutex::new(None),
        };
        let result = executor
            .execute(
                &call("fetch", json!({"path":"/app-action"})),
                &context(id),
                &CancellationToken::new(),
                &sink,
            )
            .await
            .unwrap_err();
        assert!(result.downcast_ref::<IndeterminateError>().is_some());
        assert_eq!(
            sink.saved.lock().unwrap().as_ref().unwrap()["phase"],
            "dispatching"
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn workspace_readiness_waits_for_provisioning_without_recreating() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let id = Uuid::new_v4();
    let server = tokio::spawn(async move {
        for status in ["provisioning", "ready"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let n = socket.read(&mut request).await.unwrap();
            assert!(
                String::from_utf8_lossy(&request[..n])
                    .starts_with(&format!("GET /api/v1/workspaces/{id} HTTP/1.1"))
            );
            let body = json!({"id":id,"status":status}).to_string();
            socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ).as_bytes()).await.unwrap();
        }
    });
    let executor =
        ToolExecutor::new(BuildrClient::new(&format!("http://{address}"), "test-only").unwrap());
    let sink = Events {
        saved: Mutex::new(None),
    };
    let result = executor
        .execute(
            &call("workspace_status", json!({})),
            &context(id),
            &CancellationToken::new(),
            &sink,
        )
        .await
        .unwrap();
    assert_eq!(result.content["status"], "ready");
    assert!(!result.is_error);
    server.await.unwrap();
}

#[test]
fn only_explicit_observed_terminal_exits_clear_remote_uncertainty() {
    let mut run = json!({"status":"succeeded","exit_code":0});
    assert_eq!(observed_exit_code(&run), None);
    run["disposition"] = json!("process_exited");
    assert_eq!(observed_exit_code(&run), Some(0));
    run["tracking_state"] = json!("stopped");
    assert_eq!(observed_exit_code(&run), None);
    run["tracking_state"] = json!("finished");
    run["status"] = json!("running");
    assert_eq!(observed_exit_code(&run), None);
    run["status"] = json!("failed");
    run["exit_code"] = json!(-1);
    assert_eq!(observed_exit_code(&run), None);
    run["exit_code"] = json!(256);
    assert_eq!(observed_exit_code(&run), None);
    run["exit_code"] = json!(127);
    assert_eq!(observed_exit_code(&run), Some(127));
}

#[test]
fn no_launch_proof_is_distinct_from_exit_and_rejects_inconsistent_rows() {
    let mut run = json!({"status":"failed","tracking_state":"complete","disposition":"not_started","exit_code":null});
    assert!(confirmed_not_started(&run));
    assert_eq!(observed_exit_code(&run), None);
    for (field, value) in [
        ("status", json!("running")),
        ("tracking_state", json!("stopped")),
        ("disposition", json!("indeterminate")),
        ("exit_code", json!(0)),
    ] {
        let prior = run[field].clone();
        run[field] = value;
        assert!(!confirmed_not_started(&run));
        run[field] = prior;
    }
    run.as_object_mut().unwrap().remove("exit_code");
    assert!(!confirmed_not_started(&run));
}

#[test]
fn requested_build_deadlines_cannot_disable_bounds_or_shell_authorization() {
    assert_eq!(
        ToolExecutor::permission(&call(
            "build",
            json!({"cmd":"cargo build","timeout_secs":3600})
        ))
        .unwrap(),
        Permission::Shell
    );
    for seconds in [0, u64::MAX] {
        assert!(
            ToolExecutor::permission(&call(
                "test",
                json!({"cmd":"cargo test","timeout_secs":seconds})
            ))
            .is_err()
        );
    }
    assert!(
        ToolExecutor::permission(&call("bash", json!({"cmd":"sleep 1","timeout_secs":3600})))
            .is_err()
    );
}

#[tokio::test]
async fn recovery_distinguishes_stopped_tracking_from_proven_no_launch() {
    for no_start in [false, true] {
        let id = Uuid::new_v4();
        let job = Uuid::new_v4();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let count = socket.read(&mut request).await.unwrap();
            assert!(
                String::from_utf8_lossy(&request[..count])
                    .starts_with(&format!("GET /api/v1/workspaces/{id}/runs/{job} "))
            );
            let body = if no_start {
            json!({"id":job,"workspace_id":id,"status":"failed","exit_code":null,"tracking_state":"complete","disposition":"not_started"})
        } else {
            json!({"id":job,"workspace_id":id,"status":"running","exit_code":0,"tracking_state":"stopped","disposition":"indeterminate"})
        }.to_string();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let sink = Events {
            saved: Mutex::new(Some(json!({
                "tool_call_id":"test-call","workspace_id":id,"job_id":job,
                "kind":"build","phase":"polling"
            }))),
        };
        let executor = ToolExecutor::new(
            BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap(),
        );
        let result = executor
            .execute(
                &call("build", json!({"cmd":"must never relaunch"})),
                &context(id),
                &CancellationToken::new(),
                &sink,
            )
            .await
            .unwrap();
        assert!(result.is_error);
        assert_eq!(
            result.disposition.as_deref(),
            Some(if no_start {
                "remote_not_started"
            } else {
                "remote_job_still_running"
            })
        );
        assert_eq!(result.remote_job_id, Some(job.to_string()));
        if no_start {
            assert_eq!(result.content["exit_code"], Value::Null);
        } else {
            assert_eq!(result.content["remote_exit_observed"], false);
        }
        server.await.unwrap();
    }
}

fn verify_helper(root: &Path, args: Value) -> Value {
    // Exercise the real git inspection with an actual temporary checkout. Only
    // run()'s remote cwd gate is bypassed: verify() itself is used unmodified.
    let loader = format!(
        "import base64,json,os,sys\nns={{'__name__':'helper_test'}}\nexec(base64.b64decode('{}'),ns)\nfd=os.open('.',os.O_RDONLY|os.O_DIRECTORY)\ntry:\n print(json.dumps({{'ok':True,'data':ns['verify'](fd,json.loads(base64.b64decode(sys.argv[1])))}}))\nexcept ns['Refusal'] as e:\n print(json.dumps({{'ok':False,'code':e.code}}))\nfinally:\n os.close(fd)",
        STANDARD.encode(include_str!("helper.py"))
    );
    let data = STANDARD.encode(serde_json::to_vec(&args).unwrap());
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &crate::tools::python_command(&loader, &data)])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn setup_git(root: &Path, args: &[&str]) {
    let status = std::process::Command::new("/usr/bin/git")
        .args(args)
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn empty_binding_is_real_and_remains_usable_after_file_writes() {
    let root = Scratch::new();
    assert_eq!(
        verify_helper(&root.0, json!({"repo":""}))["data"]["repo"],
        Value::Null
    );
    assert_eq!(
        helper(
            &root.0,
            "write",
            json!({"path":"app.txt","content":"new project"})
        )["ok"],
        true
    );
    assert_eq!(verify_helper(&root.0, json!({"repo":""}))["ok"], true);
    setup_git(&root.0, &["init", "--initial-branch=main"]);
    assert_eq!(
        verify_helper(&root.0, json!({"repo":""}))["code"],
        "binding_mismatch"
    );
}

#[test]
fn actual_git_origin_and_branch_must_match_not_recorded_intent() {
    let root = Scratch::new();
    setup_git(&root.0, &["init", "--initial-branch=main"]);
    setup_git(
        &root.0,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ],
    );
    assert_eq!(
        verify_helper(&root.0, json!({"repo":"OWNER/REPO","branch":"main"}))["ok"],
        true
    );
    assert_eq!(
        verify_helper(&root.0, json!({"repo":"owner/repo","branch":"other"}))["code"],
        "binding_mismatch"
    );
    setup_git(
        &root.0,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/unrelated/repo.git",
        ],
    );
    assert_eq!(
        verify_helper(&root.0, json!({"repo":"owner/repo"}))["code"],
        "binding_mismatch"
    );
    setup_git(
        &root.0,
        &[
            "remote",
            "set-url",
            "origin",
            "https://attacker.invalid/owner/repo.git",
        ],
    );
    assert_eq!(
        verify_helper(&root.0, json!({"repo":"owner/repo"}))["code"],
        "binding_mismatch"
    );
    setup_git(
        &root.0,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/owner/repo.git",
        ],
    );
    setup_git(
        &root.0,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "https://github.com/unrelated/repo.git",
        ],
    );
    assert_eq!(
        verify_helper(&root.0, json!({"repo":"owner/repo"}))["code"],
        "binding_mismatch"
    );
    setup_git(&root.0, &["config", "--unset-all", "remote.origin.pushurl"]);
    setup_git(
        &root.0,
        &[
            "config",
            "url.https://attacker.invalid/.insteadOf",
            "https://github.com/",
        ],
    );
    assert_eq!(
        verify_helper(&root.0, json!({"repo":"owner/repo"}))["code"],
        "binding_mismatch"
    );
}

#[tokio::test]
async fn empty_workspace_creation_omits_fake_repository_and_branch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let id = Uuid::new_v4();
    let server =
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            assert!(request.starts_with("POST /api/v1/workspaces "));
            let body: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert!(body.get("repo_full_name").is_none());
            assert!(body.get("branch").is_none());
            let response =
                json!({"id":id,"status":"queued","repo_full_name":null,"branch":null}).to_string();
            socket.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        ).as_bytes()).await.unwrap();
        });
    let executor = ToolExecutor::new(
        BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap(),
    );
    let mut binding = context(id);
    binding.repo.clear();
    binding.workspace_id = None;
    let sink = Events {
        saved: Mutex::new(None),
    };
    let result = executor
        .execute(
            &call("workspace_create", json!({})),
            &binding,
            &CancellationToken::new(),
            &sink,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content["repo_full_name"], Value::Null);
    server.await.unwrap();
}

#[tokio::test]
async fn repository_intent_is_only_a_reservation_not_a_verified_checkout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let id = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let server = tokio::spawn(async move {
        for (path, response) in [
            ("/api/v1/whoami".to_owned(), json!({"sub":owner})),
            (
                format!("/api/v1/workspaces/{id}"),
                json!({
                    "id":id,"user_id":owner,"status":"ready","repo_full_name":"owner/repo"
                }),
            ),
            (format!("/api/v1/workspaces/{id}/repos"), json!([])),
            ("/api/v1/whoami".to_owned(), json!({"sub":owner})),
            (
                format!("/api/v1/workspaces/{id}"),
                json!({
                    "id":id,"user_id":owner,"status":"queued","repo_full_name":"owner/repo"
                }),
            ),
            (format!("/api/v1/workspaces/{id}/repos"), json!([])),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(
                read_http_request(&mut socket)
                    .await
                    .starts_with(&format!("GET {path} "))
            );
            let body = response.to_string();
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    let client = BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap();
    assert!(client.verify_workspace(id, "owner/repo").await.is_err());
    assert_eq!(
        client
            .verify_workspace_reservation(id, "owner/repo")
            .await
            .unwrap()["id"],
        json!(id)
    );
    server.await.unwrap();
}

#[test]
fn reservations_require_matching_intent_including_explicit_empty_project() {
    assert!(
        BuildrClient::check_reservation_intent(
            &json!({"repo_full_name":"OWNER/REPO"}),
            "owner/repo",
            &[]
        )
        .is_ok()
    );
    assert!(BuildrClient::check_reservation_intent(&json!({"repo_full_name":null}), "", &[]).is_ok());
    assert!(
        BuildrClient::check_reservation_intent(&json!({"repo_full_name":"owner/repo"}), "", &[])
            .is_err()
    );
    assert!(
        BuildrClient::check_reservation_intent(&json!({"repo_full_name":null}), "owner/repo", &[])
            .is_err()
    );
    assert!(
        BuildrClient::check_reservation_intent(
            &json!({"repo_full_name":"another/repo"}),
            "owner/repo",
            &[]
        )
        .is_err()
    );
    // Buildr mirrors a session checkout as the workspace's default repository;
    // that mirror is not a contradictory intent for an empty project.
    let checkout = [json!({"dir":"reclipr","repo_full_name":"ethereumdegen/reclipr"})];
    assert!(
        BuildrClient::check_reservation_intent(&json!({"repo_full_name":"ethereumdegen/reclipr"}), "", &checkout)
            .is_ok()
    );
    let project_dir = [json!({"dir":"app","repo_full_name":"owner/repo"})];
    assert!(
        BuildrClient::check_reservation_intent(&json!({"repo_full_name":"owner/repo"}), "", &project_dir)
            .is_err()
    );
}

#[tokio::test]
async fn workspace_verification_accepts_helper_results_with_login_shell_noise() {
    let root = Scratch::new();
    let loader = format!(
        "import base64\nns={{'__name__':'helper_test'}}\nexec(base64.b64decode('{}'),ns)\nns['os'].getcwd=lambda:'/workspace/app'\nns['main']()",
        STANDARD.encode(include_str!("helper.py"))
    );
    let args = STANDARD.encode(serde_json::to_vec(&json!({
        "root":"/workspace/app","op":"verify","args":{"repo":"","branch":null}
    })).unwrap());
    let command = crate::tools::python_command(&loader, &args);
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{{ printf '%s\\n' 'login diagnostic' >&2; {command}; }} 2>&1")])
        .current_dir(&root.0).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let inspected = json!({"exit_code":0,"output":String::from_utf8(output.stdout).unwrap()});
    let workspace = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for (path, body) in [
            ("/api/v1/whoami".to_owned(), json!({"sub":owner})),
            (format!("/api/v1/workspaces/{workspace}"), json!({
                "id":workspace,"user_id":owner,"status":"ready","repo_full_name":null
            })),
            (format!("/api/v1/workspaces/{workspace}/repos"), json!([])),
            (format!("/api/v1/workspaces/{workspace}/exec"), inspected),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            assert!(request.lines().next().unwrap().contains(&path));
            let body = body.to_string();
            socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ).as_bytes()).await.unwrap();
        }
    });
    let client = BuildrClient::new(&format!("http://{address}"), "test-key").unwrap();
    let verified = client.verify_workspace(workspace, "").await.unwrap();
    assert_eq!(verified["id"], json!(workspace));
    assert!(!root.0.join(".git").exists());
    server.await.unwrap();
}

#[test]
fn helper_results_require_one_unambiguous_frame() {
    for output in [
        r#"{"ok":true,"data":{}}"#,
        "__STARKBOT_HELPER_RESULT__{\"ok\":true}\n__STARKBOT_HELPER_RESULT__{\"ok\":false}\n",
        "__STARKBOT_HELPER_RESULT__not-json\n",
    ] {
        assert!(crate::tools::parse_helper_output(output).is_err());
    }
}

#[test]
fn helper_indexes_repo_skills_and_contains_skill_reads() {
    let root = Scratch::new();
    let write = |path: &str, content: &str| {
        let full = root.0.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, content).unwrap();
    };
    write(".starkbot/skills/deploy/SKILL.md", "---\nname: deploy\ndescription: \"Ship it\"\n---\n\n# Deploy\nsteps\n");
    write(".starkbot/skills/deploy/notes/extra.md", "extra notes");
    write(".agents/skills/deploy/SKILL.md", "---\ndescription: shadowed duplicate\n---\nother");
    write(".agents/skills/secret-helper/SKILL.md", "---\ndescription: hidden one\nhide: true\n---\nbody");
    write(".claude/skills/review/SKILL.md", "---\ndescription: Review code\ndisable-model-invocation: yes\n---\nreview body");
    write(".claude/skills/Bad_Name/SKILL.md", "---\ndescription: invalid\n---\n");
    write(".claude/skills/nodesc/SKILL.md", "no frontmatter");
    std::fs::create_dir_all(root.0.join(".claude/skills/empty")).unwrap();
    write("outside.txt", "secret");
    std::os::unix::fs::symlink(root.0.join(".starkbot/skills/deploy"), root.0.join(".claude/skills/linked")).unwrap();

    let index = helper(&root.0, "skills", json!({}));
    assert_eq!(index["ok"], true, "{index}");
    let skills = index["data"]["skills"].as_array().unwrap();
    let names: Vec<_> = skills.iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["deploy", "secret-helper", "review"]);
    assert_eq!(skills[0]["path"], ".starkbot/skills/deploy");
    assert_eq!(skills[0]["description"], "Ship it");
    assert_eq!(skills[0]["hidden"], false);
    assert_eq!(skills[1]["hidden"], true);
    assert_eq!(skills[2]["hidden"], true);
    assert_eq!(index["data"]["errors"].as_array().unwrap().len(), 2);

    let body = helper(&root.0, "skill_read", json!({"dir":".starkbot/skills/deploy","path":null}));
    assert_eq!(body["data"]["content"], "# Deploy\nsteps\n");
    let extra = helper(&root.0, "skill_read", json!({"dir":".starkbot/skills/deploy","path":"notes/extra.md"}));
    assert_eq!(extra["data"]["content"], "extra notes");
    for (dir, path) in [
        (".starkbot/skills/deploy", "../../../outside.txt"),
        (".starkbot/skills/deploy", "/etc/passwd"),
        (".starkbot/skills", "deploy/SKILL.md"),
        ("src/skills/x", "SKILL.md"),
        (".claude/skills/linked", "SKILL.md"),
    ] {
        assert_eq!(helper(&root.0, "skill_read", json!({"dir":dir,"path":path}))["ok"], false, "{dir} {path}");
    }
}
