use super::*;

fn arguments() -> Value {
    json!({"repo":"app","installation_id":42,"name":"new-app","commit_message":"Publish approved app","expected_snapshot":"a".repeat(64)})
}
#[test]
fn publication_requires_compound_authority_and_runtime_only_selectors() {
    let publication = call("publish_repository", arguments());
    let permission = ToolExecutor::permission(&publication).unwrap();
    assert_eq!(permission, Permission::RepositoryPublish);
    for (write, shell, publish) in [(false,true,true),(true,false,true),(true,true,false)] {
        let policy = starkbot_core::Policy { allow_write:write,allow_shell:shell,
            allow_publish:publish,..Default::default() };
        assert!(!policy.allows(&permission));
    }
    assert!(starkbot_core::Policy::requested().allows(&permission));
    for key in ["workspace_id","dir","session_id","branch","operation_id","expected_head"] {
        let mut args = arguments();
        args[key] = json!("model-selected");
        assert!(ToolExecutor::permission(&call("publish_repository", args)).is_err(), "{key}");
    }
    // The published checkout is always named; only a checkout selector is accepted.
    let mut args = arguments();
    args.as_object_mut().unwrap().remove("repo");
    assert!(ToolExecutor::permission(&call("publish_repository", args)).is_err());
    let mut args = arguments();
    args["repo"] = json!("../app");
    assert!(ToolExecutor::permission(&call("publish_repository", args)).is_err());
    assert_eq!(ToolExecutor::permission(&call("github_installations",json!({}))).unwrap(), Permission::Read);
    assert_eq!(ToolExecutor::permission(&call("publication_snapshot",json!({"repo":"app"}))).unwrap(), Permission::Read);
    assert!(ToolExecutor::permission(&call("publication_snapshot",json!({}))).is_err());
}
#[test]
fn publication_snapshot_uses_git_negation_and_nested_ignore_rules_without_git_init() {
    let root = Scratch::new();
    std::fs::create_dir(root.0.join("src")).unwrap();
    std::fs::create_dir(root.0.join("cache")).unwrap();
    for (name,content) in [(".gitignore","*.secret\n!public.secret\n/cache/\n"),
        ("app.txt","app"),("private.secret","secret"),("public.secret","public"),
        ("src/.gitignore","*.generated\n!keep.generated\n"),
        ("src/drop.generated","generated"),("src/keep.generated","source"),("cache/big","cache")] {
        std::fs::write(root.0.join(name), content).unwrap();
    }
    let snapshot = helper(&root.0,"publication_snapshot",json!({}));
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let files:Vec<_> = snapshot["data"]["files"].as_array().unwrap().iter()
        .map(|file|file["path"].as_str().unwrap()).collect();
    assert_eq!(files,vec![".gitignore","app.txt","public.secret","src/.gitignore","src/keep.generated"]);
    assert!(!root.0.join(".git").exists());
    std::fs::write(root.0.join("private.secret"),"changed ignored data").unwrap();
    assert_eq!(helper(&root.0,"publication_snapshot",json!({}))["data"]["snapshot"],snapshot["data"]["snapshot"]);
    std::fs::write(root.0.join("app.txt"),"new source").unwrap();
    assert_ne!(helper(&root.0,"publication_snapshot",json!({}))["data"]["snapshot"],snapshot["data"]["snapshot"]);
}
fn prepare(root:&Path,args:Value)->Value {
    // Execute the actual preparer directly, bypassing only run()'s remote cwd
    // admission gate, exactly as verify_helper does for real local checkouts.
    let loader=format!(
        "import base64,json,os,sys\nns={{'__name__':'helper_test'}}\nexec(base64.b64decode('{}'),ns)\nfd=os.open('.',os.O_RDONLY|os.O_DIRECTORY)\ntry:\n print(json.dumps({{'ok':True,'data':ns['publication_prepare'](fd,json.loads(base64.b64decode(sys.argv[1])))}}))\nexcept ns['Refusal'] as e:\n print(json.dumps({{'ok':False,'code':e.code,'error':e.message}}))\nfinally:\n os.close(fd)",
        STANDARD.encode(include_str!("helper.py")));
    let data=STANDARD.encode(serde_json::to_vec(&args).unwrap());
    let output=std::process::Command::new("/bin/sh").args(["-c",&crate::tools::python_command(&loader,&data)])
        .current_dir(root).output().unwrap();
    assert!(output.status.success(),"{}",String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}
struct Preparation { operation: Uuid, journal: PathBuf }
impl Preparation {
    fn new(root: &Path) -> Self {
        let operation=Uuid::new_v4();
        Self{operation,journal:root.parent().unwrap().join(format!(".starkbot-publication-{operation}"))}
    }
    fn args(&self, hash:&Value) -> Value {
        json!({"operation_id":self.operation,"branch":"starkbot/session-owned",
            "expected_snapshot":hash,"commit_message":"Approved initial app"})
    }
}
impl Drop for Preparation { fn drop(&mut self) { let _=std::fs::remove_file(&self.journal); } }
#[test]
fn stale_source_preparation_leaves_app_checkout_usable() {
    let root=Scratch::new();
    std::fs::write(root.0.join("app.txt"),"before approval").unwrap();
    let hash=helper(&root.0,"publication_snapshot",json!({}))["data"]["snapshot"].clone();
    std::fs::write(root.0.join("app.txt"),"after approval").unwrap();
    let preparation=Preparation::new(&root.0);
    let refused=prepare(&root.0,preparation.args(&hash));
    assert_eq!(refused["code"],"stale_snapshot", "{refused}");
    assert!(!root.0.join(".git").exists());
    assert_eq!(verify_helper(&root.0,json!({"repo":null}))["ok"],true);
    assert_eq!(helper(&root.0,"write",json!({"path":"continue.txt","content":"still usable"}))["ok"],true);
}
#[test]
fn preparation_recovers_exact_commit_and_adopted_binding_accepts_ordinary_edit() {
    let root=Scratch::new();
    std::fs::write(root.0.join("app.txt"),"approved app").unwrap();
    let hash=helper(&root.0,"publication_snapshot",json!({}))["data"]["snapshot"].clone();
    let preparation=Preparation::new(&root.0);
    let args=preparation.args(&hash);
    let first=prepare(&root.0,args.clone());
    assert_eq!(first["ok"],true,"{first}");
    let second=prepare(&root.0,args);
    assert_eq!(first,second,"lost acknowledgment must recover the same commit");
    let count=std::process::Command::new("/usr/bin/git").args(["rev-list","--count","HEAD"])
        .current_dir(&root.0).output().unwrap();
    assert_eq!(String::from_utf8(count.stdout).unwrap().trim(),"1");
    assert_eq!(verify_helper(&root.0,json!({"repo":null}))["code"],"binding_mismatch");
    setup_git(&root.0,&["remote","add","origin","https://github.com/owner/new-app.git"]);
    assert_eq!(verify_helper(&root.0,json!({"repo":"owner/new-app","branch":"starkbot/session-owned"}))["ok"],true);
    let read=helper(&root.0,"read",json!({"path":"app.txt"}));
    let edited=helper(&root.0,"edit",json!({"path":"app.txt","expected_sha256":read["data"]["sha256"],"old":"approved","new":"continued"}));
    assert_eq!(edited["ok"],true,"{edited}");
    assert_eq!(std::fs::read_to_string(root.0.join("app.txt")).unwrap(),"continued app");
}
#[test]
fn interrupted_initialization_resumes_but_existing_history_is_never_reinitialized() {
    let root=Scratch::new();
    std::fs::write(root.0.join("app.txt"),"approved app").unwrap();
    let hash=helper(&root.0,"publication_snapshot",json!({}))["data"]["snapshot"].clone();
    let preparation=Preparation::new(&root.0);
    let args=preparation.args(&hash);
    // The journal owns this operation, so metadata left behind by an interrupted
    // `git init` must be completed rather than treated as authoritative history.
    std::fs::write(&preparation.journal,serde_json::to_vec(&json!({
        "identity":{"operation_id":preparation.operation,"branch":"starkbot/session-owned",
            "expected_snapshot":hash,"commit_message":"Approved initial app"},
        "timestamp":"1700000000 +0000"})).unwrap()).unwrap();
    std::fs::create_dir(root.0.join(".git")).unwrap();
    let resumed=prepare(&root.0,args.clone());
    assert_eq!(resumed["ok"],true,"{resumed}");
    assert_eq!(resumed["data"]["branch"],"starkbot/session-owned");
    assert_eq!(prepare(&root.0,args),resumed,"resume must observe the same prepared commit");

    let other=Scratch::new();
    std::fs::write(other.0.join("app.txt"),"approved app").unwrap();
    let hash=helper(&other.0,"publication_snapshot",json!({}))["data"]["snapshot"].clone();
    let preparation=Preparation::new(&other.0);
    setup_git(&other.0,&["init","--initial-branch=main"]);
    setup_git(&other.0,&["add","app.txt"]);
    // Explicit identity: CI runners have no global git user configured.
    setup_git(&other.0,&["-c","user.name=Starkbot Test","-c","user.email=test@starkbot.invalid","commit","-m","existing history"]);
    let refused=prepare(&other.0,preparation.args(&hash));
    assert_eq!(refused["code"],"binding_mismatch","{refused}");
}


/// Publication journal and published checkouts as the runtime records them.
struct PublicationEvents { state:Mutex<Value>, bound:Mutex<Vec<(Uuid,String,Value)>> }
#[async_trait]
impl RemoteEvents for PublicationEvents {
    async fn emit(&self,_:&str,_:Value)->Result<()> {Ok(())}
    async fn bind_workspace(&self,_:Uuid)->Result<()> {unreachable!()}
    async fn checkpoint(&self,state:Value)->Result<()> {*self.state.lock().unwrap()=state;Ok(())}
    async fn checkpoint_state(&self)->Result<Option<Value>> {Ok(None)}
    async fn publication_state(&self,_:Uuid)->Result<Option<Value>> {Ok(Some(self.state.lock().unwrap().clone()))}
    async fn publish_checkout(&self,workspace:Uuid,dir:&str,publication:&Value)->Result<()> {
        self.bound.lock().unwrap().push((workspace,dir.to_owned(),publication.clone()));Ok(())}
}
/// A session of the bot workspace holding the lease of its unpublished app checkout.
fn publishing(session:Uuid,workspace:Uuid)->ToolContext {
    ToolContext{session_id:session,run_id:Uuid::new_v4(),workspace_id:Some(workspace),
        checkouts:vec![starkbot_core::Checkout{lease_session_id:Some(session),..app()}],bot_workspace:Some(workspace)}
}
#[tokio::test]
async fn prepared_publication_reuses_idempotency_after_lost_admission_acknowledgment() {
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address=listener.local_addr().unwrap();
    let workspace=Uuid::new_v4();let session=Uuid::new_v4();let operation=Uuid::new_v4();let publication_id=Uuid::new_v4();
    let branch=format!("starkbot/{session}");let sha="b".repeat(40);
    let mut normalized=arguments();normalized["visibility"]=json!("private");normalized["description"]=Value::Null;
    let sink=PublicationEvents{state:Mutex::new(json!({"phase":"publication","stage":"prepared",
        "operation_id":operation,"workspace_id":workspace,"dir":"app","branch":branch,"expected_head":sha,"arguments":normalized})),bound:Mutex::new(vec![])};
    let response=json!({"id":publication_id,"workspace_id":workspace,"dir":"app","status":"succeeded",
        "repo_full_name":"owner/new-app","repository_id":123,"html_url":"https://github.com/owner/new-app",
        "branch":branch,"expected_head":sha,"observed_remote_sha":sha});
    let server=tokio::spawn(async move {
        for attempt in 0..2 {
            let (mut socket,_)=listener.accept().await.unwrap();
            let request=read_http_request(&mut socket).await;
            assert!(request.starts_with(&format!("POST /api/v1/workspaces/{workspace}/repos/app/publish ")));
            assert!(request.lines().any(|line|line.eq_ignore_ascii_case(&format!("idempotency-key: {operation}"))));
            let body:Value=serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["expected_head"],sha);assert_eq!(body["branch"],branch);assert_eq!(body["visibility"],"private");
            if attempt==0 {continue;} // Lost server acknowledgment, not a new operation.
            let body=response.to_string();
            socket.write_all(format!("HTTP/1.1 202 Accepted\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        }
    });
    let executor=ToolExecutor::new(BuildrClient::new(&format!("http://{address}"),"test-key").unwrap());
    let context=publishing(session,workspace);
    let call=call("publish_repository",arguments());
    assert!(executor.execute(&call,&context,&crate::SecretEnv::default(),&CancellationToken::new(),&sink).await.is_err());
    let result=executor.execute(&call, &context, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap();
    assert!(!result.is_error,"{result:?}");
    assert_eq!(*sink.bound.lock().unwrap(),vec![(workspace,"app".to_owned(),result.content.clone())]);
    assert_eq!(sink.state.lock().unwrap()["stage"],"succeeded");
    server.await.unwrap();
}
#[tokio::test]
async fn installation_discovery_does_not_require_or_provision_workspace() {
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();let address=listener.local_addr().unwrap();
    let server=tokio::spawn(async move {
        let(mut socket,_)=listener.accept().await.unwrap();let request=read_http_request(&mut socket).await;
        assert!(request.starts_with("GET /api/v1/github/installations "));
        let body=json!([{"id":42,"account_login":"owner","account_type":"User"}]).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    });
    let executor=ToolExecutor::new(BuildrClient::new(&format!("http://{address}"),"test-key").unwrap());
    let context=ToolContext{session_id:Uuid::new_v4(),run_id:Uuid::new_v4(),workspace_id:None,checkouts:vec![],bot_workspace:None};
    let sink=Events{saved:Mutex::new(None)};
    let result=executor.execute(&call("github_installations",json!({})), &context, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap();
    assert!(!result.is_error);assert_eq!(result.content[0]["id"],42);server.await.unwrap();
}

#[tokio::test]
async fn missing_creation_grant_resumes_known_publication_by_get_only() {
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();let address=listener.local_addr().unwrap();
    let workspace=Uuid::new_v4();let session=Uuid::new_v4();let publication_id=Uuid::new_v4();let branch=format!("starkbot/{session}");let sha="c".repeat(40);
    let mut normalized=arguments();normalized["visibility"]=json!("private");normalized["description"]=Value::Null;
    let publication=json!({"id":publication_id,"workspace_id":workspace,"dir":"app","status":"blocked",
        "branch":branch,"expected_head":sha,"code":"repository_creation_permission_required","error":"Accept repository_creation:write in the GitHub App installation"});
    let sink=PublicationEvents{state:Mutex::new(json!({"phase":"publication","stage":"observing","operation_id":Uuid::new_v4(),
        "workspace_id":workspace,"dir":"app","branch":branch,"expected_head":sha,"arguments":normalized,"publication":publication})),bound:Mutex::new(vec![])};
    let server=tokio::spawn(async move{
        for attempt in 0..2 {
            let(mut socket,_)=listener.accept().await.unwrap();let request=read_http_request(&mut socket).await;
            assert!(request.starts_with(&format!("GET /api/v1/workspaces/{workspace}/publications/{publication_id} ")));
            let mut response=publication.clone();
            if attempt==1 {
                response["status"]=json!("succeeded");response["repo_full_name"]=json!("owner/new-app");response["repository_id"]=json!(111);
                response["html_url"]=json!("https://github.com/owner/new-app");response["observed_remote_sha"]=json!(sha);
            }
            let body=response.to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        }
    });
    let executor=ToolExecutor::new(BuildrClient::new(&format!("http://{address}"),"test-key").unwrap());
    let context=publishing(session,workspace);
    let publication_call=call("publish_repository",arguments());
    let blocked=executor.execute(&publication_call, &context, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap();
    assert!(!blocked.is_error);assert_eq!(blocked.content["publication"]["code"],"repository_creation_permission_required");
    assert!(sink.bound.lock().unwrap().is_empty());
    let succeeded=executor.execute(&publication_call, &context, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap();
    assert!(!succeeded.is_error);assert_eq!(succeeded.content["observed_remote_sha"],"c".repeat(40));
    assert_eq!(sink.bound.lock().unwrap().len(),1);server.await.unwrap();
}

#[tokio::test]
async fn unknown_creation_never_permits_changed_destination_or_new_create() {
    let workspace=Uuid::new_v4();let session=Uuid::new_v4();let operation=Uuid::new_v4();
    let mut normalized=arguments();normalized["visibility"]=json!("private");normalized["description"]=Value::Null;
    let state=json!({"phase":"publication","stage":"observing","operation_id":operation,"workspace_id":workspace,"dir":"app",
        "branch":format!("starkbot/{session}"),"expected_head":"d".repeat(40),"arguments":normalized,
        "publication":{"id":Uuid::new_v4(),"status":"needs_reconciliation","phase":"creating","repository_id":null}});
    let sink=PublicationEvents{state:Mutex::new(state.clone()),bound:Mutex::new(vec![])};
    let executor=ToolExecutor::new(BuildrClient::new("http://127.0.0.1:9","test-key").unwrap());
    let context=publishing(session,workspace);
    let mut changed=arguments();changed["name"]=json!("different-name");
    let error=executor.execute(&call("publish_repository",changed), &context, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap_err();
    assert!(error.to_string().contains("publication already owns this source"),"{error}");
    assert_eq!(*sink.state.lock().unwrap(),state);assert!(sink.bound.lock().unwrap().is_empty());
    // An unfinished publication resumes only while its session still holds the app lease.
    let moved=ToolContext{checkouts:vec![starkbot_core::Checkout{lease_session_id:Some(Uuid::new_v4()),..app()}],..context.clone()};
    let error=executor.execute(&call("publish_repository",arguments()), &moved, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap_err();
    assert!(error.to_string().contains("lease of checkout app moved"),"{error}");
    // A journal bound to another checkout or workspace is never resumed here.
    let other=publishing(session,Uuid::new_v4());
    let error=executor.execute(&call("publish_repository",arguments()), &other, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap_err();
    assert!(error.to_string().contains("binding changed"),"{error}");
    assert_eq!(*sink.state.lock().unwrap(),state);assert!(sink.bound.lock().unwrap().is_empty());
}

#[tokio::test]
async fn authoritative_precreation_rejection_allows_new_approved_destination_preserving_commit() {
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();let address=listener.local_addr().unwrap();
    let workspace=Uuid::new_v4();let session=Uuid::new_v4();let operation=Uuid::new_v4();let sha="e".repeat(40);
    let branch=format!("starkbot/{session}");
    let mut normalized=arguments();normalized["visibility"]=json!("private");normalized["description"]=Value::Null;
    let state=json!({"phase":"publication","stage":"observing","operation_id":operation,"workspace_id":workspace,"dir":"app",
        "branch":branch,"expected_head":sha,"arguments":normalized,
        "publication":{"id":Uuid::new_v4(),"status":"failed","phase":"preflight","repository_id":null,"code":"repository_name_unavailable"}});
    let sink=PublicationEvents{state:Mutex::new(state),bound:Mutex::new(vec![])};
    let response=json!({"id":Uuid::new_v4(),"workspace_id":workspace,"dir":"app","status":"succeeded",
        "repo_full_name":"owner/different-name","repository_id":987,"html_url":"https://github.com/owner/different-name",
        "branch":branch,"expected_head":sha,"observed_remote_sha":sha});
    let server=tokio::spawn(async move{
        let(mut socket,_)=listener.accept().await.unwrap();let request=read_http_request(&mut socket).await;
        assert!(request.starts_with(&format!("POST /api/v1/workspaces/{workspace}/repos/app/publish ")));
        let key=request.lines().find_map(|line|{let(name,value)=line.split_once(':')?;
            name.eq_ignore_ascii_case("idempotency-key").then(||Uuid::parse_str(value.trim()).unwrap())}).unwrap();
        assert_ne!(key,operation);
        let body:Value=serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["name"],"different-name");assert_eq!(body["expected_head"],sha);assert_eq!(body["branch"],branch);
        let body=response.to_string();
        socket.write_all(format!("HTTP/1.1 202 Accepted\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    });
    let executor=ToolExecutor::new(BuildrClient::new(&format!("http://{address}"),"test-key").unwrap());
    let context=publishing(session,workspace);
    let mut changed=arguments();changed["name"]=json!("different-name");
    let result=executor.execute(&call("publish_repository",changed), &context, &crate::SecretEnv::default(), &CancellationToken::new(), &sink).await.unwrap();
    assert!(!result.is_error);assert_eq!(sink.state.lock().unwrap()["previous_operation_id"],json!(operation));
    assert_eq!(sink.bound.lock().unwrap().len(),1);server.await.unwrap();
}
