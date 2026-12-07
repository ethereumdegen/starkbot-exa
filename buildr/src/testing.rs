//! Loopback Buildr simulator for tests (`cfg(test)` or the `testing` feature; never
//! in production builds). It serves the Buildr routes the adapter uses over plain
//! HTTP, backed by real local git checkouts, and runs the *real* remote helper for
//! helper commands. Only the helper's `/workspace/<dir>` cwd identity is mapped to
//! the local scratch directory, exactly like the unit-test helper loader.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

/// Mutable simulator state; tests inspect and steer it between calls.
pub struct SimState {
    pub owner: Uuid,
    /// Workspace status (`ready`, `hibernated`, …); execs are refused (HTTP 400) unless `ready`.
    pub status: String,
    /// Buildr's default-checkout mirror (`workspaces.repo_full_name`).
    pub repo_full_name: Option<String>,
    /// `GET /workspaces/{id}/repos` records.
    pub repos: Vec<Value>,
    /// `GET /github/repos` response body.
    pub github: Value,
    /// Every request as `(method, path, body)`.
    pub requests: Vec<(String, String, Value)>,
    /// Make the next clones fail with this git output (exit 128), creating nothing.
    pub clone_failure: Option<String>,
    /// Perform the next clone, then drop the connection without a response.
    pub drop_clone: bool,
    /// `(dir, branch)` of every push.
    pub pushed: Vec<(String, String)>,
    /// GitHub account that owns repositories created by publication.
    pub publish_owner: String,
    /// Publications created by `POST /workspaces/{id}/repos/{dir}/publish` (all succeed).
    pub publications: Vec<Value>,
    /// Pull requests opened by `POST /workspaces/{id}/pull-request`.
    pub pull_requests: Vec<Value>,
    /// Make pull-request creation fail with HTTP 502 and this message (GitHub refusal).
    pub pull_request_refusal: Option<String>,
    /// Failures of upcoming pull-request creations, each consumed by one request.
    pub pull_request_faults: Vec<PullRequestFault>,
    /// Make `git op=pull` fail (exit 1) with this message, as a network error would.
    pub pull_failure: Option<String>,
    /// GitHub pull requests readable through `GET /github/pull` (and listed by
    /// `GET /github/pulls`, newest number first), in Buildr's response shape plus `repo`
    /// (`owner/name`). Only repositories listed in `github` are reachable; files' patches
    /// define the commentable lines.
    pub github_pulls: Vec<Value>,
    /// GitHub issues readable through `GET /github/issue` (and listed by
    /// `GET /github/issues`), in Buildr's response shape plus `repo`.
    pub github_issues: Vec<Value>,
    /// CI of commits served by `GET /github/checks`: Buildr's response shape without
    /// `ref`, plus `repo` and `refs` (branch/tag names resolving to its `sha`).
    pub github_checks: Vec<Value>,
    /// Reviews posted by `POST /workspaces/{id}/pull-request/review`, as received
    /// plus their `id`.
    pub reviews: Vec<Value>,
    /// Detached build/test runs (`POST /workspaces/{id}/build|test`). The simulator runs
    /// each command to completion inside the launch request, so `GET .../runs/{id}`
    /// always observes its process exit.
    pub runs: Vec<Value>,
    /// Transient failures of upcoming execs, each consumed by the first exec of its operation.
    pub exec_faults: Vec<ExecFault>,
    /// More workspaces of the account in `GET /workspaces`, after the simulated one; their
    /// `GET /workspaces/{id}/repos` is not served (404).
    pub other_workspaces: Vec<Value>,
    /// Return `env` values unredacted, as a Buildr that failed to redact them would,
    /// so tests can prove the runtime's own redaction.
    pub leak_env: bool,
}

/// A transient Buildr failure of one exec (as when the workspace exec fails upstream):
/// HTTP `status` for the next exec of helper operation `op` (`sh` for a plain command),
/// returned after running it when `applied`, else without running it.
pub struct ExecFault {
    pub op: String,
    pub status: u16,
    pub applied: bool,
}

/// One failed pull-request creation.
pub enum PullRequestFault {
    /// Buildr answered 502 and DigitalOcean App Platform replaced the response with its
    /// own HTML page (status 504, `x-do-orig-status: 502`), dropping the body. `opened`
    /// opens the pull request first (the failure came after GitHub created it).
    Replaced { opened: bool },
    /// A definite refusal: HTTP `status` with a JSON `error` (e.g. 422 for a base branch
    /// that does not exist).
    Refused { status: u16, message: String },
}

pub struct FakeBuildr {
    pub url: String,
    pub workspace: Uuid,
    pub state: Arc<Mutex<SimState>>,
    root: PathBuf,
    server: tokio::task::JoinHandle<()>,
}

impl FakeBuildr {
    /// A ready workspace owned by the API key's account, holding only the empty `app` dir.
    pub async fn start() -> Self {
        let root = std::env::temp_dir().join(format!("starkbot-fake-buildr-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("app")).unwrap();
        // git reports canonical toplevel paths (macOS /var → /private/var).
        let root = std::fs::canonicalize(root).unwrap();
        let workspace = Uuid::new_v4();
        let state = Arc::new(Mutex::new(SimState {
            owner: Uuid::new_v4(),
            status: "ready".into(),
            repo_full_name: None,
            repos: Vec::new(),
            github: json!({"installation_id":null,"installations":[],"repos":[]}),
            requests: Vec::new(),
            clone_failure: None,
            drop_clone: false,
            pushed: Vec::new(),
            publish_owner: "octo-owner".into(),
            publications: Vec::new(),
            pull_requests: Vec::new(),
            pull_request_refusal: None,
            pull_request_faults: Vec::new(),
            pull_failure: None,
            github_pulls: Vec::new(),
            github_issues: Vec::new(),
            github_checks: Vec::new(),
            reviews: Vec::new(),
            runs: Vec::new(),
            exec_faults: Vec::new(),
            other_workspaces: Vec::new(),
            leak_env: false,
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (shared, base) = (state.clone(), root.clone());
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (state, root) = (shared.clone(), base.clone());
                tokio::spawn(async move { serve(socket, workspace, state, root).await });
            }
        });
        Self { url, workspace, state, root, server }
    }
    /// Local path of a workspace directory.
    pub fn dir(&self, dir: &str) -> PathBuf {
        self.root.join(dir)
    }
    /// Run local git in a checkout (test assertions only).
    pub fn git(&self, dir: &str, args: &[&str]) -> String {
        let output = git(&self.dir(dir), args);
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }
    /// Local branch names in a checkout.
    pub fn branches(&self, dir: &str) -> Vec<String> {
        self.git(dir, &["branch", "--format=%(refname:short)"])
            .lines()
            .map(str::to_owned)
            .collect()
    }
    /// Commit `content` to `path` on the simulated GitHub repository's `branch` (as if
    /// merged upstream after the clone); returns the new commit SHA.
    pub fn upstream_commit(&self, dir: &str, branch: &str, path: &str, content: &str) -> String {
        let upstream = upstream_dir(&self.dir(dir));
        assert!(git(&upstream, &["switch", "--quiet", branch]).status.success());
        std::fs::write(upstream.join(path), content).unwrap();
        assert!(git(&upstream, &["add", "-A"]).status.success());
        assert!(git(&upstream, &["commit", "--quiet", "-m", &format!("Upstream change to {path}")]).status.success());
        String::from_utf8(git(&upstream, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned()
    }
    /// Requests whose path ends with `suffix`.
    pub fn requests_to(&self, method: &str, suffix: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(m, p, _)| m == method && p.ends_with(suffix))
            .map(|(_, _, body)| body.clone())
            .collect()
    }
    /// The operation of every exec received, in order: the helper operation, or `sh`
    /// for a plain command.
    pub fn exec_ops(&self) -> Vec<String> {
        self.requests_to("POST", "/exec").iter().map(|body| exec_op(body["cmd"].as_str().unwrap())).collect()
    }
    /// Create a checkout as if cloned outside this session (e.g. an unrecorded clone).
    pub fn seed_checkout(&self, repo: &str, dir: &str) {
        create_upstream(&self.dir(dir), repo);
        let mut state = self.state.lock().unwrap();
        state.repos.push(json!({"workspace_id":self.workspace,"dir":dir,"repo_full_name":repo}));
        state.repo_full_name.get_or_insert_with(|| repo.to_owned());
    }
}
impl Drop for FakeBuildr {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("/usr/bin/git")
        .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Upstream Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Upstream Author")
        .env("GIT_COMMITTER_EMAIL", "author@example.invalid")
        .current_dir(dir)
        .output()
        .unwrap()
}

/// A fresh clone of a fixture upstream: two commits, AGENTS.md, a GitHub origin.
fn create_upstream(dir: &Path, repo: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| assert!(git(dir, args).status.success(), "git {args:?}");
    run(&["init", "--initial-branch=main"]);
    std::fs::write(dir.join("README.md"), format!("# {repo}\n")).unwrap();
    std::fs::write(dir.join("AGENTS.md"), "# Agent rules\nRun the tests before committing.\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "Initial commit"]);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/clips.rs"), "pub fn trim_clip() {}\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-m", "Add clip trimming"]);
    run(&["remote", "add", "origin", &format!("https://github.com/{repo}.git")]);
    // A real clone knows origin/main; GitHub itself is simulated by an upstream clone
    // beside the workspace that `pull` fetches from (see `FakeBuildr::upstream_commit`).
    run(&["update-ref", "refs/remotes/origin/main", "refs/heads/main"]);
    let upstream = upstream_dir(dir);
    std::fs::create_dir_all(upstream.parent().unwrap()).unwrap();
    assert!(git(dir, &["clone", "--quiet", ".", upstream.to_str().unwrap()]).status.success());
}
/// The simulated GitHub repository of the checkout at `dir`.
fn upstream_dir(dir: &Path) -> PathBuf {
    dir.parent().unwrap().join(".upstream").join(dir.file_name().unwrap())
}

async fn read_request(socket: &mut TcpStream) -> Option<(String, String, Value)> {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0u8; 8192];
        let count = socket.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]).into_owned();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                let mut line = headers.lines().next()?.split(' ');
                let method = line.next()?.to_owned();
                let path = line.next()?.to_owned();
                let body = serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap_or(Value::Null);
                return Some((method, path, body));
            }
        }
    }
}

async fn serve(mut socket: TcpStream, workspace: Uuid, state: Arc<Mutex<SimState>>, root: PathBuf) {
    let Some((method, path, body)) = read_request(&mut socket).await else { return };
    state.lock().unwrap().requests.push((method.clone(), path.clone(), body.clone()));
    let base = format!("/api/v1/workspaces/{workspace}");
    let response = match (method.as_str(), path.as_str()) {
        ("GET", "/api/v1/whoami") => Some(json!({"sub":state.lock().unwrap().owner})),
        ("GET", "/api/v1/billing/plan") => Some(json!({
            "execution":{"async_builds":true,"per_run_timeouts":true,"restart_tracking":true},
            "entitlement":{"build_timeout_secs":600,"exec_timeout_secs":60},
        })),
        ("POST", p) if p == format!("{base}/build") || p == format!("{base}/test") => match env(&body) {
            Err(message) => return refuse(&mut socket, 400, &message).await,
            Ok(env) => {
                let mut run = exec(&root, body["repo"].as_str().unwrap(), body["cmd"].as_str().unwrap(), &env);
                redact(&mut run, &env, state.lock().unwrap().leak_env);
                let succeeded = run["exit_code"] == 0;
                run["id"] = json!(Uuid::new_v4());
                run["workspace_id"] = json!(workspace);
                run["kind"] = json!(&p[base.len() + 1..]);
                run["status"] = json!(if succeeded { "succeeded" } else { "failed" });
                run["disposition"] = json!("process_exited");
                run["tracking_state"] = json!("complete");
                run["deadline_at"] = json!((chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339());
                state.lock().unwrap().runs.push(run.clone());
                Some(run)
            }
        },
        ("GET", p) if p.starts_with(&format!("{base}/runs/")) => {
            let id = &p[format!("{base}/runs/").len()..];
            state.lock().unwrap().runs.iter().find(|run| run["id"] == id).cloned()
        }
        ("GET", "/api/v1/github/repos") => Some(state.lock().unwrap().github.clone()),
        ("GET", "/api/v1/workspaces") => {
            let s = state.lock().unwrap();
            let simulated = json!({"id":workspace,"user_id":s.owner,"name":"bot workspace","status":s.status,"repo_full_name":s.repo_full_name,
                "repo_count":s.repos.len(),"created_at":"2026-12-01T00:00:00Z","last_active_at":"2026-12-04T00:00:00Z","sprite_name":"internal-sprite"});
            Some(Value::Array(std::iter::once(simulated).chain(s.other_workspaces.iter().cloned()).collect()))
        }
        ("GET", p) if p == base => {
            let s = state.lock().unwrap();
            Some(json!({"id":workspace,"user_id":s.owner,"status":s.status,"repo_full_name":s.repo_full_name}))
        }
        // The simulator serves one workspace: creating "provisions" it (ready at once).
        ("POST", "/api/v1/workspaces") => {
            let mut s = state.lock().unwrap();
            s.status = "ready".into();
            s.repo_full_name = body["repo_full_name"].as_str().map(str::to_owned);
            Some(json!({"id":workspace,"user_id":s.owner,"status":s.status,"repo_full_name":s.repo_full_name,"name":body["name"]}))
        }
        ("POST", p) if p == format!("{base}/wake") || p == format!("{base}/hibernate") => {
            let mut s = state.lock().unwrap();
            s.status = if p.ends_with("/wake") { "ready" } else { "hibernated" }.into();
            Some(json!({"id":workspace,"user_id":s.owner,"status":s.status,"repo_full_name":s.repo_full_name}))
        }
        ("GET", p) if p == format!("{base}/repos") => Some(Value::Array(state.lock().unwrap().repos.clone())),
        ("POST", p) if p == format!("{base}/clone") => {
            let repo = body["repo_full_name"].as_str().unwrap().to_owned();
            let dir = body["dir"].as_str().unwrap().to_owned();
            let (failure, drop) = {
                let mut s = state.lock().unwrap();
                (s.clone_failure.clone(), std::mem::take(&mut s.drop_clone))
            };
            if let Some(output) = failure {
                Some(json!({"op":"clone","output":output,"exit_code":128,"ok":false,"repo":dir}))
            } else {
                create_upstream(&root.join(&dir), &repo);
                {
                    let mut s = state.lock().unwrap();
                    s.repos.push(json!({"workspace_id":workspace,"dir":dir,"repo_full_name":repo}));
                    s.repo_full_name.get_or_insert_with(|| repo.clone());
                }
                if drop {
                    return; // The clone happened; the response is lost.
                }
                Some(json!({"op":"clone","output":format!("Cloned {repo} into {dir}"),"exit_code":0,"ok":true,"repo":dir}))
            }
        }
        ("POST", p) if p == format!("{base}/exec") => {
            let (dir, cmd) = (body["repo"].as_str().unwrap(), body["cmd"].as_str().unwrap());
            let env = match env(&body) {
                Ok(env) => env,
                Err(message) => return refuse(&mut socket, 400, &message).await,
            };
            let op = exec_op(cmd);
            let not_ready = {
                let s = state.lock().unwrap();
                (s.status != "ready").then(|| s.status.clone())
            };
            let failure = match not_ready {
                // Buildr refuses an exec in a workspace that is not ready and runs nothing.
                Some(status) => Some((400, false, format!("workspace is not ready (status: {status}) — wake it first"))),
                None => {
                    let mut s = state.lock().unwrap();
                    s.exec_faults.iter().position(|fault| fault.op == op).map(|index| s.exec_faults.remove(index))
                        .map(|fault| (fault.status, fault.applied, "workspace exec failed".to_owned()))
                }
            };
            if let Some((status, applied, message)) = failure {
                if applied {
                    exec(&root, dir, cmd, &env);
                }
                return refuse(&mut socket, status, &message).await;
            }
            let mut output = exec(&root, dir, cmd, &env);
            redact(&mut output, &env, state.lock().unwrap().leak_env);
            Some(output)
        }
        ("POST", p) if p == format!("{base}/git") => {
            let dir = body["repo"].as_str().unwrap();
            let local = root.join(dir);
            let output = match body["op"].as_str().unwrap() {
                "commit" => {
                    let added = git(&local, &["add", "-A"]);
                    assert!(added.status.success());
                    git(&local, &["commit", "-m", body["message"].as_str().unwrap()])
                }
                "push" => {
                    let branch = body["branch"].as_str().unwrap_or("HEAD").to_owned();
                    state.lock().unwrap().pushed.push((dir.to_owned(), branch.clone()));
                    track_push(&local, &branch)
                }
                "pull" => {
                    // Authenticated `git pull --ff-only origin <branch>`, fetched from the
                    // simulated upstream; `pull_failure` makes it fail like a network error.
                    let branch = body["branch"].as_str().unwrap_or("main").to_owned();
                    let failure = state.lock().unwrap().pull_failure.clone();
                    match failure {
                        Some(message) => Command::new("/bin/sh").args(["-c", &format!("echo '{message}' >&2; exit 1")]).output().unwrap(),
                        None => {
                            let upstream = upstream_dir(&local);
                            let fetched = git(&local, &["fetch", "--quiet", upstream.to_str().unwrap(), &format!("+refs/heads/{branch}:refs/remotes/origin/{branch}")]);
                            if fetched.status.success() { git(&local, &["merge", "--ff-only", "--quiet", &format!("refs/remotes/origin/{branch}")]) } else { fetched }
                        }
                    }
                }
                op => git(&local, &[op]),
            };
            let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            let code = output.status.code().unwrap_or(1);
            Some(json!({"op":body["op"],"output":text,"exit_code":code,"ok":code == 0,"repo":dir}))
        }
        ("POST", p) if p.starts_with(&format!("{base}/repos/")) && p.ends_with("/publish") => {
            let dir = p[format!("{base}/repos/").len()..p.len() - "/publish".len()].to_owned();
            let branch = body["branch"].as_str().unwrap().to_owned();
            let local = root.join(&dir);
            let mut s = state.lock().unwrap();
            let existing = s.publications.iter().find(|p| p["dir"] == dir.as_str() && p["branch"] == branch.as_str() && p["expected_head"] == body["expected_head"]).cloned();
            Some(existing.unwrap_or_else(|| {
                let head = git(&local, &["rev-parse", "--verify", &format!("refs/heads/{branch}")]);
                let head = String::from_utf8_lossy(&head.stdout).trim().to_owned();
                assert_eq!(json!(head), body["expected_head"], "publication must push the prepared commit");
                let full_name = format!("{}/{}", s.publish_owner, body["name"].as_str().unwrap());
                assert!(git(&local, &["remote", "add", "origin", &format!("https://github.com/{full_name}.git")]).status.success());
                s.repos.push(json!({"workspace_id":workspace,"dir":dir,"repo_full_name":full_name}));
                s.pushed.push((dir.clone(), branch.clone()));
                assert!(track_push(&local, &branch).status.success());
                // The new GitHub repository, as the simulated upstream later pulls fetch from.
                let upstream = upstream_dir(&local);
                std::fs::create_dir_all(upstream.parent().unwrap()).unwrap();
                assert!(git(&local, &["clone", "--quiet", "--branch", &branch, ".", upstream.to_str().unwrap()]).status.success());
                let publication = json!({"id":Uuid::new_v4(),"workspace_id":workspace,"dir":dir,"status":"succeeded",
                    "repo_full_name":full_name,"repository_id":s.publications.len() + 1,"html_url":format!("https://github.com/{full_name}"),
                    "branch":branch,"expected_head":head,"observed_remote_sha":head});
                s.publications.push(publication.clone());
                publication
            }))
        }
        ("GET", p) if p.starts_with(&format!("{base}/publications/")) => {
            let id = &p[format!("{base}/publications/").len()..];
            state.lock().unwrap().publications.iter().find(|p| p["id"] == id).cloned()
        }
        _ => None,
    };
    let (status, body) = match response {
        Some(value) => ("200 OK", value.to_string()),
        None if method == "POST" && path == format!("{base}/pull-request") => {
            let fault = {
                let mut s = state.lock().unwrap();
                (!s.pull_request_faults.is_empty()).then(|| s.pull_request_faults.remove(0))
            };
            let (status, body) = match fault {
                Some(PullRequestFault::Replaced { opened }) => {
                    if opened {
                        let _ = pull_request(&state, &body);
                    }
                    let page = "<html><body>504 Gateway Timeout</body></html>";
                    let _ = socket
                        .write_all(format!("HTTP/1.1 504 Gateway Timeout\r\nContent-Type: text/html; charset=utf-8\r\nx-do-orig-status: 502\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len()).as_bytes())
                        .await;
                    return;
                }
                Some(PullRequestFault::Refused { status, message }) => (format!("{status} Refused"), json!({"error":message}).to_string()),
                None => match pull_request(&state, &body) {
                    Ok(value) => ("200 OK".to_owned(), value.to_string()),
                    Err((status, message)) => (status.to_owned(), json!({"error":message}).to_string()),
                },
            };
            let _ = socket
                .write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                .await;
            return;
        }
        None if method == "GET" && path.starts_with("/api/v1/github/") => match github_read(&state, &path) {
            Ok(value) => ("200 OK", value.to_string()),
            Err((status, message)) => (status, json!({"error":message}).to_string()),
        },
        None if method == "POST" && path == format!("{base}/pull-request/review") => match review_pull(&state, &body) {
            Ok(value) => ("201 Created", value.to_string()),
            Err((status, message)) => (status, json!({"error":message}).to_string()),
        },
        None => ("404 Not Found", json!({"error":"not found"}).to_string()),
    };
    let _ = socket
        .write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
        .await;
}

/// A real push updates the remote-tracking ref; the simulator has no remote, so it
/// records the pushed branch there (which `pull_request` checks) and fails like git
/// when the branch does not exist.
fn track_push(local: &Path, branch: &str) -> std::process::Output {
    git(local, &["update-ref", &format!("refs/remotes/origin/{branch}"), &format!("refs/heads/{branch}")])
}

/// Buildr's pull-request contract: title required, base defaults to `main` (the
/// fixture's default branch), head == base is a 400, and an open pull request for the
/// same head/base is returned with `created: false`.
fn pull_request(state: &Mutex<SimState>, body: &Value) -> Result<Value, (&'static str, String)> {
    let mut s = state.lock().unwrap();
    let title = body["title"].as_str().filter(|t| !t.trim().is_empty()).ok_or(("400 Bad Request", "a pull request needs a title".to_owned()))?;
    let dir = body["repo"].as_str().unwrap_or_default();
    let full_name = s.repos.iter().find(|r| r["dir"] == dir).and_then(|r| r["repo_full_name"].as_str()).map(str::to_owned)
        .ok_or(("400 Bad Request", format!("{dir} has no GitHub remote — a pull request needs one")))?;
    let head = body["head"].as_str().ok_or(("400 Bad Request", "no branch to propose".to_owned()))?.to_owned();
    let base = body["base"].as_str().unwrap_or("main").to_owned();
    if head == base {
        return Err(("400 Bad Request", format!("{head} is already the branch you would merge into")));
    }
    if let Some(message) = s.pull_request_refusal.clone() {
        return Err(("502 Bad Gateway", message));
    }
    if let Some(open) = s.pull_requests.iter().find(|pr| pr["head"] == head.as_str() && pr["base"] == base.as_str() && pr["full_name"] == full_name.as_str()) {
        let mut existing = open.clone();
        existing["created"] = json!(false);
        return Ok(existing);
    }
    let number = s.pull_requests.len() + 1;
    let pr = json!({"number":number,"html_url":format!("https://github.com/{full_name}/pull/{number}"),"state":"open",
        "title":title,"created":true,"head":head,"base":base,"full_name":full_name,"draft":body["draft"],"body":body["body"]});
    s.pull_requests.push(pr.clone());
    Ok(pr)
}

/// Whether `repo` is in the installations' listing (`github`).
fn reachable(s: &SimState, repo: &str) -> Result<(), (&'static str, String)> {
    let reachable = s.github["repos"].as_array().into_iter().flatten()
        .any(|r| r["full_name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(repo)));
    if !reachable {
        return Err(("403 Forbidden", format!("{repo} is not accessible to any of your GitHub installations")));
    }
    Ok(())
}

/// The entries of `records` belonging to `repo`, without their `repo` field.
fn of_repo(records: &[Value], repo: &str) -> Vec<Value> {
    records.iter()
        .filter(|record| record["repo"].as_str().is_some_and(|r| r.eq_ignore_ascii_case(repo)))
        .map(|record| {
            let mut record = record.clone();
            record.as_object_mut().unwrap().remove("repo");
            record
        })
        .collect()
}

/// The reachable pull request `repo`#`number`: 403 for a repository outside the
/// installations' listing, 404 for an unknown number.
fn find_pull(s: &SimState, repo: &str, number: u64) -> Result<Value, (&'static str, String)> {
    reachable(s, repo)?;
    of_repo(&s.github_pulls, repo).into_iter().find(|pr| pr["number"] == number)
        .ok_or(("404 Not Found", format!("pull request {repo}#{number} not found")))
}

/// Query parameter `name` of `path`.
fn query_param(path: &str, name: &str) -> Option<String> {
    let url = reqwest::Url::parse(&format!("http://sim{path}")).unwrap();
    url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned())
}

/// Buildr's installation-scoped GitHub reads: `pulls`, `pull`, `issues`, `issue` and
/// `checks` of a reachable `repo`. Listings are newest (highest number) first, paged by
/// `page`/`per_page` (default 30, max 50) with `has_more`.
fn github_read(state: &Mutex<SimState>, path: &str) -> Result<Value, (&'static str, String)> {
    let route = path["/api/v1/github/".len()..].split('?').next().unwrap_or_default();
    let s = state.lock().unwrap();
    let param = |name: &str| query_param(path, name);
    let repo = param("repo").ok_or(("400 Bad Request", "repo is required".to_owned()))?;
    reachable(&s, &repo)?;
    let number = || param("number").and_then(|n| n.parse::<u64>().ok()).ok_or(("400 Bad Request", "number is required".to_owned()));
    let state_filter = param("state").unwrap_or_else(|| "open".into());
    if !matches!(state_filter.as_str(), "open" | "closed" | "all") {
        return Err(("400 Bad Request", "state must be open, closed or all".into()));
    }
    let page_of = |mut items: Vec<Value>| -> Result<Value, (&'static str, String)> {
        let page: usize = param("page").map_or(Ok(1), |p| p.parse()).map_err(|_| ("400 Bad Request", "invalid page".to_owned()))?;
        let per_page = param("per_page").map_or(Ok(30), |p| p.parse::<usize>()).map_err(|_| ("400 Bad Request", "invalid per_page".to_owned()))?.min(50);
        items.sort_by_key(|item| std::cmp::Reverse(item["number"].as_u64()));
        let start = page.max(1).saturating_sub(1) * per_page;
        let has_more = items.len() > start + per_page;
        Ok(json!({"items":items.into_iter().skip(start).take(per_page).collect::<Vec<_>>(),"page":page,"has_more":has_more}))
    };
    let state_matches = |item: &Value| state_filter == "all" || item["state"] == state_filter.as_str();
    match route {
        "pull" => find_pull(&s, &repo, number()?),
        "pulls" => {
            let (head, base) = (param("head"), param("base"));
            page_of(of_repo(&s.github_pulls, &repo).into_iter()
                .filter(|pr| state_matches(pr)
                    && head.as_deref().is_none_or(|head| pr["head"]["ref"] == head)
                    && base.as_deref().is_none_or(|base| pr["base"]["ref"] == base))
                .map(|pr| json!({"number":pr["number"],"title":pr["title"],"state":pr["state"],"draft":pr["draft"],"merged":pr["merged"],
                    "author":pr["author"],"head":{"ref":pr["head"]["ref"],"sha":pr["head"]["sha"]},"base":{"ref":pr["base"]["ref"]},
                    "created_at":pr["created_at"],"updated_at":pr["updated_at"],"merged_at":pr["merged_at"],"url":pr["url"]}))
                .collect())
        }
        "issue" => {
            let number = number()?;
            of_repo(&s.github_issues, &repo).into_iter().find(|issue| issue["number"] == number)
                .ok_or(("404 Not Found", format!("issue {repo}#{number} not found")))
        }
        "issues" => {
            let labels: Vec<String> = param("labels").map(|l| l.split(',').map(str::to_owned).collect()).unwrap_or_default();
            page_of(of_repo(&s.github_issues, &repo).into_iter()
                .filter(|issue| state_matches(issue)
                    && labels.iter().all(|label| issue["labels"].as_array().into_iter().flatten().any(|l| l == label.as_str())))
                .map(|issue| json!({"number":issue["number"],"title":issue["title"],"state":issue["state"],"author":issue["author"],
                    "labels":issue["labels"],"comments":issue["comments"].as_array().map_or(0, Vec::len),
                    "created_at":issue["created_at"],"updated_at":issue["updated_at"],"url":issue["url"]}))
                .collect())
        }
        "checks" => {
            let git_ref = param("ref").ok_or(("400 Bad Request", "ref is required".to_owned()))?;
            let mut ci = of_repo(&s.github_checks, &repo).into_iter()
                .find(|ci| ci["sha"] == git_ref.as_str() || ci["refs"].as_array().into_iter().flatten().any(|r| r == git_ref.as_str()))
                .ok_or(("404 Not Found", format!("no commit found for ref {git_ref} in {repo}")))?;
            let ci_object = ci.as_object_mut().unwrap();
            ci_object.remove("refs");
            ci_object.insert("ref".into(), json!(git_ref));
            Ok(ci)
        }
        _ => Err(("404 Not Found", "not found".into())),
    }
}

/// Head-side line numbers a unified-diff `patch` shows (added and context lines).
fn diff_lines(patch: &str) -> Vec<u64> {
    let mut lines = Vec::new();
    let mut next = 0;
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            next = header.split(' ').find_map(|part| part.strip_prefix('+'))
                .and_then(|range| range.split(',').next()?.parse().ok())
                .unwrap_or(0);
        } else if next > 0 && !line.starts_with('-') && !line.starts_with('\\') {
            lines.push(next);
            next += 1;
        }
    }
    lines
}

/// Buildr's review contract: a `COMMENT` review; an inline comment off the diff is a
/// 422 naming its path:line and posts nothing.
fn review_pull(state: &Mutex<SimState>, body: &Value) -> Result<Value, (&'static str, String)> {
    let mut s = state.lock().unwrap();
    let repo = body["repo"].as_str().unwrap_or_default().to_owned();
    let number = body["number"].as_u64().unwrap_or_default();
    let pull = find_pull(&s, &repo, number)?;
    for comment in body["comments"].as_array().into_iter().flatten() {
        let (path, line) = (comment["path"].as_str().unwrap_or_default(), comment["line"].as_u64().unwrap_or_default());
        let in_diff = pull["files"].as_array().into_iter().flatten().any(|file| {
            file["filename"] == path && diff_lines(file["patch"].as_str().unwrap_or_default()).contains(&line)
        });
        if !in_diff {
            return Err(("422 Unprocessable Entity", format!("inline comment on {path}:{line} is not on a line of the pull request diff")));
        }
    }
    let id = 9000 + s.reviews.len() as u64;
    let mut review = body.clone();
    review["id"] = json!(id);
    review["event"] = json!("COMMENT");
    s.reviews.push(review);
    Ok(json!({"id":id,"url":format!("https://github.com/{repo}/pull/{number}#pullrequestreview-{id}")}))
}

/// The base64 query of a helper command; `None` for a plain shell command.
fn helper_data(cmd: &str) -> Option<&str> {
    cmd.starts_with("/usr/bin/env -i PATH=/usr/bin:/bin /usr/bin/python3 -I -S -c ")
        .then(|| cmd.rsplit_once(" '").unwrap().1.trim_end_matches('\''))
}

/// The helper operation an exec runs, or `sh` for a plain command.
fn exec_op(cmd: &str) -> String {
    helper_data(cmd).map_or_else(|| "sh".to_owned(), |data| {
        let query: Value = serde_json::from_slice(&STANDARD.decode(data).unwrap()).unwrap();
        query["op"].as_str().unwrap().to_owned()
    })
}

/// A JSON error response, as Buildr refuses a request.
async fn refuse(socket: &mut TcpStream, status: u16, message: &str) {
    let error = json!({"error":message}).to_string();
    let _ = socket
        .write_all(format!("HTTP/1.1 {status} Failure\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}", error.len()).as_bytes())
        .await;
}

/// The request's `env` under Buildr's rules (the adapter's own [`crate::env`] checks),
/// or the 400 message, which names the variable but never its value.
fn env(body: &Value) -> Result<BTreeMap<String, String>, String> {
    let env: BTreeMap<String, String> = match body.get("env") {
        None => return Ok(BTreeMap::new()),
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| "env must be an object of strings".to_owned())?,
    };
    crate::env::SecretEnv::new(env.clone()).map_err(|error| error.to_string())?;
    Ok(env)
}

/// Buildr replaces every env value in command output with `[redacted:NAME]`, longest first.
fn redact(result: &mut Value, env: &BTreeMap<String, String>, leak: bool) {
    let Some(output) = result["output"].as_str().filter(|_| !leak) else { return };
    let mut values: Vec<(&String, &String)> = env.iter().collect();
    values.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
    let redacted = values.into_iter().fold(output.to_owned(), |text, (name, value)| text.replace(value.as_str(), &format!("[redacted:{name}]")));
    result["output"] = json!(redacted);
}

/// Helper commands run the real helper with only its cwd identity mapped; any
/// other command runs in `/bin/sh` inside the local checkout directory with `env`.
fn exec(root: &Path, dir: &str, cmd: &str, env: &BTreeMap<String, String>) -> Value {
    let local = root.join(dir);
    let output = if let Some(data) = helper_data(cmd) {
        let query: Value = serde_json::from_slice(&STANDARD.decode(data).unwrap()).unwrap();
        assert_eq!(query["root"], format!("/workspace/{dir}"), "helper root must match the exec dir");
        let fake = format!("/workspace/{dir}");
        let real = local.to_string_lossy();
        let loader = format!(
            "import base64\nns={{'__name__':'helper_sim'}}\nexec(base64.b64decode('{}'),ns)\nns['os'].getcwd=lambda:'{fake}'\nrp=ns['os'].path.realpath\nns['os'].path.realpath=lambda p,*a,**k:'{real}' if p=='.' else rp(p,*a,**k)\norig=ns['git']\ndef mapped(*a,**k):\n r=orig(*a,**k)\n if isinstance(r.stdout,str): r.stdout=r.stdout.replace('{real}','{fake}')\n return r\nns['git']=mapped\nns['main']()",
            STANDARD.encode(include_str!("helper.py"))
        );
        Command::new("/usr/bin/python3")
            .args(["-I", "-S", "-c", &loader, data])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&local)
            .output()
            .unwrap()
    } else {
        Command::new("/bin/sh")
            .args(["-c", cmd])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs(env)
            .current_dir(&local)
            .output()
            .unwrap()
    };
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    json!({"output":text,"exit_code":output.status.code().unwrap_or(1)})
}
