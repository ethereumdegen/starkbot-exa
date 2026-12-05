//! A bot's Agent Chat sessions share one persistent Buildr workspace and its
//! checkouts (real PostgreSQL, stub Buildr simulator).
use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use serde_json::{Value,json};
use sqlx::Row;
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::FakeBuildr;
use starkbot_core::{Policy,ToolCall,ToolResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn start(f:&Fixture,session:Uuid)->(RunRuntime,Uuid) {
    let run=Uuid::new_v4();let holder=Uuid::new_v4();
    f.running_run(session,run,1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '5 minutes'")
        .bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row=sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    (RunRuntime::new(f.state.clone(),store::session(&row).unwrap(),Fence{pool:f.runtime.clone(),project_id:f.project_id,run_id:run,holder,token:1}),run)
}
async fn finish(f:&Fixture,run:Uuid) {
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
}
async fn completed(runtime:&RunRuntime,id:&str,name:&str,arguments:Value)->ToolResult {
    let call=ToolCall{id:id.into(),name:name.into(),arguments};
    match runtime.tool(&call,&CancellationToken::new()).await.unwrap() {
        ToolAction::Completed(result)=>result,
        ToolAction::AwaitingInput(reason)=>panic!("{name} unexpectedly paused: {reason}"),
    }
}
/// Point the fixture's live Buildr connection at the simulator. The project grants
/// provisioning, writes and shell, never publish.
async fn connect(f:&mut Fixture,fake:&FakeBuildr) {
    let project=Policy{allow_provision:true,allow_write:true,allow_shell:true,..Policy::default()};
    sqlx::query("INSERT INTO project_settings(project_id,policy) VALUES($1,$2) ON CONFLICT(project_id) DO UPDATE SET policy=EXCLUDED.policy")
        .bind(f.project_id).bind(serde_json::to_value(project).unwrap()).execute(&f.pool).await.unwrap();
    f.controller_origin(&fake.url).await;
    let client=starkbot_buildr::BuildrClient::new(&fake.url,"fixture-key").unwrap();
    f.state.buildr=Some(client.clone());f.state.executor=Some(starkbot_buildr::ToolExecutor::new(client));
}
/// Two unbound sessions of the fixture bot (Agent Chat: no repository).
async fn bot_sessions(f:&mut Fixture,fake:&FakeBuildr)->(Uuid,Uuid) {
    let (a,b)=(f.session().await,f.session().await);
    sqlx::query("UPDATE sessions SET policy=$2 WHERE project_id=$1")
        .bind(f.project_id).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    connect(f,fake).await;
    (a,b)
}
async fn lease(f:&Fixture,workspace:Uuid)->Option<Uuid> {
    sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'")
        .bind(workspace).fetch_one(&f.pool).await.unwrap()
}
async fn binding(f:&Fixture,session:Uuid)->Option<Uuid> {
    sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap()
}
/// The project withholds provisioning: it needs an exact-action approval.
async fn withhold_provisioning(f:&Fixture) {
    let project=Policy{allow_write:true,allow_shell:true,..Policy::default()};
    sqlx::query("UPDATE project_settings SET policy=$2 WHERE project_id=$1")
        .bind(f.project_id).bind(serde_json::to_value(project).unwrap()).execute(&f.pool).await.unwrap();
}
/// Approval rows and `approval_requested` events of `run`, as (call name, permission).
async fn approvals(f:&Fixture,run:Uuid)->(Vec<String>,Vec<Value>) {
    let rows=sqlx::query_scalar("SELECT tool_call->>'name' FROM approvals WHERE run_id=$1 ORDER BY created_at")
        .bind(run).fetch_all(&f.pool).await.unwrap();
    let events=sqlx::query_scalar("SELECT data->'permission' FROM events WHERE run_id=$1 AND kind='approval_requested' ORDER BY id")
        .bind(run).fetch_all(&f.pool).await.unwrap();
    (rows,events)
}
async fn awaiting(runtime:&RunRuntime,id:&str,name:&str) {
    let call=ToolCall{id:id.into(),name:name.into(),arguments:json!({})};
    let action=runtime.tool(&call,&CancellationToken::new()).await.unwrap();
    assert!(matches!(action,ToolAction::AwaitingInput(_)),"{name} must await approval");
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn attaching_to_the_bot_workspace_needs_no_approval_but_waking_it_does() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,b)=bot_sessions(&mut f,&fake).await;
    withhold_provisioning(&f).await;
    f.bind_workspace(a,fake.workspace).await;
    fake.state.lock().unwrap().status="hibernated".into();
    let (runtime,run)=start(&f,b).await;
    let attached=completed(&runtime,"attach","workspace_create",json!({"name":"anything"})).await;
    assert!(!attached.is_error,"{:?}",attached.content);
    assert_eq!((attached.content["attached"].clone(),attached.content["status"].clone()),(json!(true),json!("hibernated")));
    assert_eq!(approvals(&f,run).await,(vec![],vec![]),"attaching requests no approval");
    assert_eq!(binding(&f,b).await,Some(fake.workspace));
    assert!(fake.requests_to("POST","/api/v1/workspaces").is_empty()&&fake.requests_to("POST","/wake").is_empty(),
        "attaching neither provisions nor wakes");
    // Waking stays workspace_wake's own provisioning decision.
    awaiting(&runtime,"wake","workspace_wake").await;
    assert_eq!(approvals(&f,run).await,(vec!["workspace_wake".into()],vec![json!("provision")]));
    assert!(fake.requests_to("POST","/wake").is_empty());
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn provisioning_the_bot_workspace_needs_approval() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,_)=bot_sessions(&mut f,&fake).await;
    withhold_provisioning(&f).await;
    let (runtime,run)=start(&f,a).await;
    awaiting(&runtime,"create","workspace_create").await;
    assert_eq!(approvals(&f,run).await,(vec!["workspace_create".into()],vec![json!("provision")]));
    let target:Value=sqlx::query_scalar("SELECT binding->'target' FROM approvals WHERE run_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(target,json!({"bot_workspace":null}));
    assert!(fake.requests_to("POST","/api/v1/workspaces").is_empty());
    assert_eq!(binding(&f,a).await,None);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_deleted_bot_workspace_is_retired_and_its_replacement_needs_approval() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,b)=bot_sessions(&mut f,&fake).await;
    withhold_provisioning(&f).await;
    f.bind_workspace(a,fake.workspace).await;
    fake.state.lock().unwrap().status="deleted".into();
    let (runtime,run)=start(&f,b).await;
    let retired=completed(&runtime,"attach","workspace_create",json!({})).await;
    assert!(retired.is_error&&retired.content["error"].as_str().unwrap().contains("call workspace_create again"),"{:?}",retired.content);
    let left:i64=sqlx::query_scalar("SELECT count(*) FROM bot_workspaces WHERE project_id=$1").bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(left,0,"the deleted workspace is retired");
    assert_eq!(approvals(&f,run).await,(vec![],vec![]));
    awaiting(&runtime,"create","workspace_create").await;
    assert_eq!(approvals(&f,run).await,(vec!["workspace_create".into()],vec![json!("provision")]));
    assert!(fake.requests_to("POST","/api/v1/workspaces").is_empty(),"nothing is provisioned before approval");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn bot_sessions_share_one_workspace_with_working_tree_leases_and_per_session_branches() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,b)=bot_sessions(&mut f,&fake).await;
    let workspace=fake.workspace;

    // A provisions the bot's workspace, clones a repository and leaves uncommitted work.
    let (runtime,run)=start(&f,a).await;
    let created=completed(&runtime,"create","workspace_create",json!({})).await;
    assert!(!created.is_error,"{:?}",created.content);
    assert_eq!(fake.requests_to("POST","/api/v1/workspaces").len(),1);
    let bot=sqlx::query("SELECT workspace_id,integration_id,integration_version,created_by_session FROM bot_workspaces WHERE project_id=$1")
        .bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(bot.get::<Uuid,_>("workspace_id"),workspace);assert_eq!(bot.get::<Uuid,_>("integration_id"),f.buildr_id);
    assert_eq!(bot.get::<i64,_>("integration_version"),1);assert_eq!(bot.get::<Uuid,_>("created_by_session"),a);
    assert_eq!(binding(&f,a).await,Some(workspace));
    let app=sqlx::query("SELECT repo,created_by_session,lease_session_id,run_id,call_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='app'")
        .bind(workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(app.get::<Option<String>,_>("repo"),None,"the workspace's own app directory is an unpublished checkout");
    assert_eq!(app.get::<Uuid,_>("created_by_session"),a);assert_eq!(app.get::<Option<Uuid>,_>("lease_session_id"),None);
    assert_eq!(app.get::<Option<Uuid>,_>("run_id"),Some(run));assert_eq!(app.get::<Option<String>,_>("call_id").as_deref(),Some("create"));
    let cloned=completed(&runtime,"clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})).await;
    assert!(!cloned.is_error,"{:?}",cloned.content);
    let wrote=completed(&runtime,"write","write",json!({"repo":"reclipr","path":"NOTES.md","content":"A notes\n"})).await;
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(lease(&f,workspace).await,Some(a));
    finish(&f,run).await;

    // B attaches with no Buildr create call.
    let (runtime,run)=start(&f,b).await;
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    let context=store::tool_context(&mut tx,b,run).await.unwrap();
    assert_eq!((context.workspace_id,context.bot_workspace),(None,Some(workspace)));
    tx.commit().await.unwrap();
    let attached=completed(&runtime,"attach","workspace_create",json!({})).await;
    assert!(!attached.is_error,"{:?}",attached.content);
    assert_eq!(attached.content["attached"],true);
    assert_eq!(attached.content["checkouts"],json!([
        {"repo":null,"dir":"app","branch":null,"default_branch":null,"lease_session_id":null},
        {"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":null,"default_branch":"main","lease_session_id":a,
         "lease":{"session_id":a,"holder":"idle"}}]));
    assert_eq!(fake.requests_to("POST","/api/v1/workspaces").len(),1,"attaching provisions nothing");
    assert_eq!(binding(&f,b).await,Some(workspace));
    // B reads A's checkout as it is, uncommitted work included, without taking the lease.
    let read=completed(&runtime,"read","read",json!({"repo":"ethereumdegen/reclipr","path":"NOTES.md"})).await;
    assert_eq!(read.content["content"],"A notes\n","{:?}",read.content);
    // A is idle but left a dirty tree: B cannot mutate it without the user's approval
    // to take A's uncommitted changes over; the request names A.
    let write=ToolCall{id:"write".into(),name:"write".into(),arguments:json!({"repo":"reclipr","path":"B.md","content":"B\n"})};
    let waiting=runtime.tool(&write,&CancellationToken::new()).await.unwrap();
    assert!(matches!(&waiting,ToolAction::AwaitingInput(reason) if reason.contains(&a.to_string())),"B's write must await taking over A's changes");
    assert!(!fake.dir("reclipr").join("B.md").exists());
    assert_eq!(lease(&f,workspace).await,Some(a));
    // A repository already checked out is never cloned or recorded again.
    let again=completed(&runtime,"reclone","repo_clone",json!({"repo":"EthereumDegen/Reclipr"})).await;
    assert_eq!(again.content["already_cloned"],true,"{:?}",again.content);
    assert_eq!(fake.requests_to("POST","/clone").len(),1);
    finish(&f,run).await;

    // A commits: its tree is clean on its own branch.
    let (runtime,run)=start(&f,a).await;
    let committed=completed(&runtime,"commit","git",json!({"op":"commit","message":"A notes","repo":"reclipr"})).await;
    assert!(!committed.is_error,"{:?}",committed.content);
    let (branch_a,branch_b)=(format!("starkbot/{a}"),format!("starkbot/{b}"));
    assert_eq!(fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),branch_a);
    finish(&f,run).await;

    // Now B takes idle A's clean lease. The tree sits on A's branch with A's unmerged
    // commit, and main moved upstream: before B's write, the tree moves to the freshly
    // fetched origin/main (detached), and B's first commit puts it on B's own branch.
    let upstream=fake.upstream_commit("reclipr","main","UPSTREAM.md","merged elsewhere\n");
    let (runtime,run)=start(&f,b).await;
    let wrote=completed(&runtime,"write","write",json!({"repo":"reclipr","path":"B.md","content":"B\n"})).await;
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(lease(&f,workspace).await,Some(b));
    assert_eq!(fake.git("reclipr",&["rev-parse","--abbrev-ref","HEAD"]),"HEAD","detached");
    assert_eq!(fake.git("reclipr",&["rev-parse","HEAD"]),upstream);
    assert!(fake.dir("reclipr").join("UPSTREAM.md").exists()&&!fake.dir("reclipr").join("NOTES.md").exists(),"A's unmerged work is not B's base");
    assert_eq!((&wrote.content["checkout_synced"]["base"],&wrote.content["checkout_synced"]["sha"]),(&json!("origin/main"),&json!(upstream)));
    let synced:Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_synced'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!((&synced["dir"],&synced["base"],&synced["sha"],&synced["previous"]),(&json!("reclipr"),&json!("origin/main"),&json!(upstream),&json!(branch_a)));
    let acquired:Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_acquired'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(acquired["previous_session_id"],json!(a));
    let committed=completed(&runtime,"commit","git",json!({"op":"commit","message":"B notes","repo":"reclipr"})).await;
    assert!(!committed.is_error,"{:?}",committed.content);
    assert_eq!(fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),branch_b);
    assert_eq!(fake.git("reclipr",&["log","-1","--format=%s",&branch_a]),"A notes");
    assert_eq!(fake.git("reclipr",&["log","-3","--format=%s",&branch_b]),"B notes\nUpstream change to UPSTREAM.md\nAdd clip trimming","branches stay per session, on the fresh base");
    let branches:Vec<(Uuid,String)>=sqlx::query_as("SELECT session_id,branch FROM checkout_branches WHERE workspace_id=$1 ORDER BY created_at").bind(workspace).fetch_all(&f.pool).await.unwrap();
    assert_eq!(branches,vec![(a,branch_a.clone()),(b,branch_b.clone())]);
    finish(&f,run).await;

    // The bot page shows the workspace, its checkouts and the lease holder.
    let(status,page)=f.request("GET","/bot-workspace",Some(&f.read_key),None).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{page}");
    assert_eq!(page["workspace_id"],json!(workspace));assert_eq!(page["status"],"ready");assert_eq!(page["current_connection"],true);
    assert_eq!((&page["checkouts"][0]["dir"],&page["checkouts"][0]["repo"]),(&json!("app"),&Value::Null));
    assert_eq!(page["checkouts"][1]["lease_session_id"],json!(b));
    assert_eq!(page["checkouts"][1]["branches"],json!([branch_a,branch_b]));
    assert_eq!(page["sessions"].as_array().unwrap().len(),2);

    // Releasing keeps the bot workspace and its checkouts. A holds no lease; B left its
    // tree dirty, so B keeps the lease until it returns and the tree is clean.
    let(status,body)=f.request("POST",&format!("/sessions/{a}/release-workspace"),Some(&f.key),Some(json!({}))).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{body}");
    std::fs::write(fake.dir("reclipr").join("scratch.txt"),"wip\n").unwrap();
    let(status,body)=f.request("POST",&format!("/sessions/{b}/release-workspace"),Some(&f.key),Some(json!({}))).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{body}");
    assert_eq!((binding(&f,a).await,binding(&f,b).await),(None,None));
    assert_eq!(lease(&f,workspace).await,Some(b),"a dirty tree keeps its lease");
    let audit:Value=sqlx::query_scalar("SELECT data FROM audit_log WHERE action='workspace_released' AND resource_id=$1").bind(b).fetch_one(&f.pool).await.unwrap();
    assert_eq!(audit["leases_kept"],json!(["reclipr"]));
    let kept:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM bot_workspaces WHERE workspace_id=$1),(SELECT count(*) FROM workspace_checkouts WHERE workspace_id=$1)")
        .bind(workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(kept,(1,2),"release never deletes the bot workspace or its checkouts");
    assert!(fake.dir("reclipr").join("scratch.txt").exists());
    // B re-attaches, cleans up, and a clean release frees the lease.
    let (runtime,run)=start(&f,b).await;
    assert!(!completed(&runtime,"reattach","workspace_create",json!({})).await.is_error);
    finish(&f,run).await;
    std::fs::remove_file(fake.dir("reclipr").join("scratch.txt")).unwrap();
    let(status,body)=f.request("POST",&format!("/sessions/{b}/release-workspace"),Some(&f.key),Some(json!({}))).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{body}");
    assert_eq!(lease(&f,workspace).await,None);
    assert_eq!(fake.requests_to("POST","/api/v1/workspaces").len(),1);

    // Other bots never see or bind the workspace.
    let other=f.project().await;
    let mut tx=store::tenant_tx(&f.runtime,other).await.unwrap();
    for table in ["bot_workspaces","workspace_checkouts","checkout_branches"] {
        let visible:i64=sqlx::query_scalar(&format!("SELECT count(*) FROM {table}")).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(visible,0,"another bot cannot see {table}");
    }
    drop(tx);
    let stranger=Uuid::new_v4();
    sqlx::query("INSERT INTO sessions(id,project_id,policy) VALUES($1,$2,$3)")
        .bind(stranger).bind(other).bind(serde_json::to_value(Policy::default()).unwrap()).execute(&f.pool).await.unwrap();
    assert!(sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1").bind(stranger).bind(workspace)
        .execute(&f.pool).await.is_err(),"another bot's session cannot bind the bot workspace");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn scheduler_admits_one_running_run_per_shared_workspace() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,b)=bot_sessions(&mut f,&fake).await;
    let workspace=fake.workspace;
    f.bind_workspace(a,workspace).await;f.bind_workspace(b,workspace).await;
    let (running,queued)=(Uuid::new_v4(),Uuid::new_v4());
    f.running_run(a,running,1).await;
    f.running_run(b,queued,0).await;
    sqlx::query("UPDATE runs SET status='queued' WHERE id=$1").bind(queued).execute(&f.pool).await.unwrap();
    let next:Option<Uuid>=sqlx::query_scalar("SELECT id FROM starkbot_next_run()").fetch_optional(&f.pool).await.unwrap();
    assert_eq!(next,Some(running),"the queued run of the same workspace is never selected");
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    assert!(store::workspace_busy(&mut tx,workspace,queued).await.unwrap());
    assert!(!store::workspace_busy(&mut tx,workspace,running).await.unwrap());
    drop(tx);
    finish(&f,running).await;
    let next:Option<Uuid>=sqlx::query_scalar("SELECT id FROM starkbot_next_run()").fetch_optional(&f.pool).await.unwrap();
    assert_eq!(next,Some(queued));
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn bot_workspaces_serve_only_their_creating_connection_and_are_never_reused() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,b)=bot_sessions(&mut f,&fake).await;
    let (old,new)=(fake.workspace,Uuid::new_v4());
    f.bind_workspace(a,old).await;
    sqlx::query("INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session,run_id,call_id,lease_session_id) VALUES($1,$2,'ethereumdegen/reclipr','reclipr',$3,$4,'clone',$3)")
        .bind(f.project_id).bind(old).bind(a).bind(Uuid::new_v4()).execute(&f.pool).await.unwrap();
    // A session binds only its own bot's current workspace.
    assert!(sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1").bind(b).bind(Uuid::new_v4())
        .execute(&f.pool).await.is_err(),"a session cannot hold a dedicated workspace");

    // Runs pinned to the creating connection use the workspace; after the connection is
    // replaced, runs see no binding (tools refuse, workspace_create re-attaches/creates).
    let current=Uuid::new_v4();f.running_run(a,current,1).await;
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    let context=store::tool_context(&mut tx,a,current).await.unwrap();
    assert_eq!((context.workspace_id,context.checkouts.len()),(Some(old),2));
    tx.commit().await.unwrap();
    finish(&f,current).await;
    sqlx::query("UPDATE project_integrations SET version=2 WHERE id=$1").bind(f.buildr_id).execute(&f.pool).await.unwrap();
    let replaced=Uuid::new_v4();f.running_run(a,replaced,1).await;
    sqlx::query("UPDATE runs SET integration_version=2 WHERE id=$1").bind(replaced).execute(&f.pool).await.unwrap();
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    let context=store::tool_context(&mut tx,a,replaced).await.unwrap();
    assert_eq!((context.workspace_id,context.bot_workspace,context.checkouts.len()),(None,None,0),"a stale bot workspace is never used");
    let view=store::tool_context(&mut tx,a,Uuid::nil()).await.unwrap();
    assert_eq!(view.workspace_id,Some(old),"read-only views still show the binding");
    tx.commit().await.unwrap();
    finish(&f,replaced).await;

    // The replacement keeps a tombstone: the old workspace is never recorded or bound
    // again, by this bot or another, even while a session still sits in it.
    sqlx::query("UPDATE bot_workspaces SET workspace_id=$2,integration_version=2 WHERE project_id=$1").bind(f.project_id).bind(new).execute(&f.pool).await.unwrap();
    assert!(sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1").bind(b).bind(old)
        .execute(&f.pool).await.is_err(),"a replaced bot workspace cannot be bound");
    assert!(sqlx::query("INSERT INTO sessions(id,project_id,policy,workspace_id) VALUES($1,$2,$3,$4)")
        .bind(Uuid::new_v4()).bind(f.project_id).bind(serde_json::to_value(Policy::default()).unwrap()).bind(old)
        .execute(&f.pool).await.is_err(),"a new session cannot claim the replaced workspace");
    assert!(sqlx::query("UPDATE bot_workspaces SET workspace_id=$2 WHERE project_id=$1").bind(f.project_id).bind(old)
        .execute(&f.pool).await.is_err(),"a tombstoned workspace is never recorded again");
    let other=f.project().await;
    let creator=Uuid::new_v4();
    sqlx::query("INSERT INTO sessions(id,project_id,policy) VALUES($1,$2,$3)")
        .bind(creator).bind(other).bind(serde_json::to_value(Policy::default()).unwrap()).execute(&f.pool).await.unwrap();
    let connection=Uuid::new_v4();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext,metadata) SELECT $1,$2,kind,name,secret_ciphertext,metadata FROM project_integrations WHERE id=$3")
        .bind(connection).bind(other).bind(f.buildr_id).execute(&f.pool).await.unwrap();
    let record="INSERT INTO bot_workspaces(project_id,workspace_id,integration_id,integration_version,created_by_session) VALUES($1,$2,$3,1,$4)";
    assert!(sqlx::query(record).bind(other).bind(old).bind(connection).bind(creator)
        .execute(&f.pool).await.is_err(),"another bot cannot record a tombstoned workspace");
    sqlx::query(record).bind(other).bind(Uuid::new_v4()).bind(connection).bind(creator).execute(&f.pool).await.unwrap();
    // The current bot workspace binds normally.
    sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1").bind(b).bind(new).execute(&f.pool).await.unwrap();
    let leased:Option<Uuid>=sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'").bind(old).fetch_one(&f.pool).await.unwrap();
    assert_eq!(leased,Some(a),"the old checkout and its lease are untouched");
    drop(fake);f.cleanup().await;
}
