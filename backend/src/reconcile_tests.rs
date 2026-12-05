//! A write/edit whose outcome Buildr did not confirm is reconciled by reading the file
//! back through the runtime's journal, and the run continues; one left unresolved by a
//! run that ended is settled by the same read-back. Real PostgreSQL and the loopback
//! Buildr simulator with injected transient exec failures.
use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use serde_json::{Value,json};
use sha2::{Digest,Sha256};
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::{ExecFault,FakeBuildr};
use starkbot_core::{Message,Policy,ToolCall,ToolResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn runtime(f:&Fixture,session:Uuid)->(RunRuntime,Uuid) {
    let run=Uuid::new_v4();let holder=Uuid::new_v4();
    f.running_run(session,run,1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '5 minutes'")
        .bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row=sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    (RunRuntime::new(f.state.clone(),store::session(&row).unwrap(),Fence{pool:f.runtime.clone(),project_id:f.project_id,run_id:run,holder,token:1}),run)
}
/// A session attached to the bot's simulated workspace; write and shell are granted.
async fn bound_session(f:&mut Fixture,fake:&FakeBuildr)->Uuid {
    let session=f.session().await;
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1")
        .bind(session).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    f.bind_workspace(session,fake.workspace).await;
    let project=Policy{allow_write:true,allow_shell:true,..Policy::default()};
    sqlx::query("INSERT INTO project_settings(project_id,policy) VALUES($1,$2) ON CONFLICT(project_id) DO UPDATE SET policy=EXCLUDED.policy")
        .bind(f.project_id).bind(serde_json::to_value(project).unwrap()).execute(&f.pool).await.unwrap();
    f.controller_origin(&fake.url).await;
    let client=starkbot_buildr::BuildrClient::new(&fake.url,"fixture-key").unwrap();
    f.state.buildr=Some(client.clone());f.state.executor=Some(starkbot_buildr::ToolExecutor::new(client));
    session
}
async fn tool(runtime:&RunRuntime,id:&str,name:&str,arguments:Value)->ToolAction {
    runtime.tool(&ToolCall{id:id.into(),name:name.into(),arguments},&CancellationToken::new()).await.unwrap()
}
async fn completed(runtime:&RunRuntime,id:&str,name:&str,arguments:Value)->ToolResult {
    match tool(runtime,id,name,arguments).await {
        ToolAction::Completed(result)=>result,
        ToolAction::AwaitingInput(reason)=>panic!("{name} unexpectedly paused: {reason}"),
    }
}
async fn journal_state(f:&Fixture,run:Uuid,call:&str)->String {
    sqlx::query_scalar("SELECT state FROM tool_invocations WHERE run_id=$1 AND call_id=$2").bind(run).bind(call).fetch_one(&f.pool).await.unwrap()
}
/// Make the next exec of helper operation `op` fail with HTTP `status`, after running it when `applied`.
fn fail(fake:&FakeBuildr,op:&str,status:u16,applied:bool) {
    fake.state.lock().unwrap().exec_faults.push(ExecFault{op:op.into(),status,applied});
}
fn execs(fake:&FakeBuildr,op:&str)->usize {
    fake.exec_ops().iter().filter(|o| *o==op).count()
}
fn sha(content:&str)->String {
    format!("{:x}",Sha256::digest(content.as_bytes()))
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn unconfirmed_writes_and_edits_are_reconciled_and_the_run_continues() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=bound_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    let app=fake.dir("app");

    // Applied before Buildr's 502: read back as success and never repeated.
    fail(&fake,"write",502,true);
    let applied=completed(&runtime,"applied","write",json!({"path":"notes.md","content":"notes\n"})).await;
    assert!(!applied.is_error&&applied.content["state"]=="applied","{}",applied.content);
    // Not applied: dispatched exactly once more.
    fail(&fake,"write",502,false);
    let retried=completed(&runtime,"retried","write",json!({"path":"todo.md","content":"todo\n"})).await;
    assert!(!retried.is_error,"{}",retried.content);
    assert_eq!(std::fs::read_to_string(app.join("todo.md")).unwrap(),"todo\n");
    // An edit applied before the 502 is not applied twice.
    fail(&fake,"edit",502,true);
    let edited=completed(&runtime,"edited","edit",json!({"path":"notes.md","expected_sha256":sha("notes\n"),"old":"notes","new":"notes\nmore notes"})).await;
    assert!(!edited.is_error&&edited.content["state"]=="applied","{}",edited.content);
    assert_eq!(std::fs::read_to_string(app.join("notes.md")).unwrap(),"notes\nmore notes\n");
    assert_eq!((execs(&fake,"write"),execs(&fake,"edit")),(3,1));
    // Neither the intended result nor the expected original: an error result the model
    // can act on (re-read), not a cancelled run.
    std::fs::write(app.join("other.md"),"elsewhere\n").unwrap();
    fail(&fake,"write",502,false);
    let unknown=completed(&runtime,"unknown","write",json!({"path":"other.md","content":"mine\n"})).await;
    assert!(unknown.is_error&&unknown.content["state"]=="unknown","{}",unknown.content);
    assert!(unknown.content["error"].as_str().unwrap().contains("read the file again"),"{}",unknown.content);
    assert_eq!(execs(&fake,"write"),4,"an unknown state is never retried");
    for call in ["applied","retried","edited","unknown"] {
        assert_eq!(journal_state(&f,run,call).await,"completed","{call}");
    }
    // The run continues: a read retries through two 503s.
    fail(&fake,"read",503,false);fail(&fake,"read",503,false);
    let read=completed(&runtime,"read","read",json!({"path":"notes.md"})).await;
    assert_eq!(read.content["content"],"notes\nmore notes\n","{}",read.content);
    let errors:i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1 AND kind='error'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(errors,0,"no indeterminate mutation was recorded");

    // A mutation that cannot be verified keeps the indeterminate path.
    fail(&fake,"sh",502,true);
    assert!(matches!(tool(&runtime,"shell","bash",json!({"cmd":"echo hi"})).await,ToolAction::AwaitingInput(_)));
    assert_eq!(journal_state(&f,run,"shell").await,"indeterminate");
    assert_eq!(execs(&fake,"sh"),1);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_reconciliation_interrupted_by_a_restart_resumes_its_read_back() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=bound_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='app'")
        .bind(fake.workspace).bind(session).execute(&f.pool).await.unwrap();
    // The previous worker stopped after journaling an unconfirmed dispatch as reconciling.
    let call=ToolCall{id:"interrupted".into(),name:"write".into(),arguments:json!({"path":"notes.md","content":"notes\n"})};
    let value=serde_json::to_value(&call).unwrap();
    let checkpoint=json!({"tool_call_id":call.id,"workspace_id":fake.workspace,"kind":"write","phase":"reconciling","may_retry":true,"cause":"HTTP 502: workspace exec failed"});
    sqlx::query("INSERT INTO tool_invocations(project_id,run_id,call_id,call,digest,permission,state,checkpoint,fence) VALUES($1,$2,$3,$4,$5,'write','started',$6,1)")
        .bind(f.project_id).bind(run).bind(&call.id).bind(&value).bind(store::digest(&value).unwrap()).bind(&checkpoint)
        .execute(&f.pool).await.unwrap();
    let result=match runtime.tool(&call,&CancellationToken::new()).await.unwrap() {
        ToolAction::Completed(result)=>result,
        ToolAction::AwaitingInput(reason)=>panic!("the interrupted reconciliation paused: {reason}"),
    };
    assert!(!result.is_error,"{}",result.content);
    assert_eq!(std::fs::read_to_string(fake.dir("app").join("notes.md")).unwrap(),"notes\n");
    assert_eq!(execs(&fake,"write"),1,"dispatched once, as the remaining retry");
    assert_eq!(journal_state(&f,run,"interrupted").await,"completed");
    let saved:Value=sqlx::query_scalar("SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id='interrupted'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(saved["phase"],"completed");
    drop(fake);f.cleanup().await;
}

/// Another session attached to the workspace, holding `dir`'s lease, whose cancelled run
/// left `call` unresolved with `checkpoint` (as a Buildr 502 left a write before writes
/// were reconciled: `indeterminate`, a `dispatching` checkpoint naming no dir).
async fn stale_holder(f:&Fixture,fake:&FakeBuildr,dir:&str,call:&ToolCall,permission:&str,checkpoint:Value)->(Uuid,Uuid) {
    let holder=f.session().await;
    f.bind_workspace(holder,fake.workspace).await;
    let run=Uuid::new_v4();
    f.running_run(holder,run,1).await;
    sqlx::query("UPDATE runs SET status='cancelled' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let value=serde_json::to_value(call).unwrap();
    sqlx::query("INSERT INTO tool_invocations(project_id,run_id,call_id,call,digest,permission,state,checkpoint,fence) VALUES($1,$2,$3,$4,$5,$6,'indeterminate',$7,1)")
        .bind(f.project_id).bind(run).bind(&call.id).bind(&value).bind(store::digest(&value).unwrap()).bind(permission).bind(&checkpoint)
        .execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$3 WHERE workspace_id=$1 AND dir=$2")
        .bind(fake.workspace).bind(dir).bind(holder).execute(&f.pool).await.unwrap();
    (holder,run)
}
fn dispatching(fake:&FakeBuildr,call:&str,kind:&str)->Value {
    json!({"tool_call_id":call,"workspace_id":fake.workspace,"kind":kind,"phase":"dispatching"})
}
async fn invocation(f:&Fixture,run:Uuid,call:&str)->(String,Value) {
    sqlx::query_as("SELECT state,COALESCE(result,'null'::jsonb) FROM tool_invocations WHERE run_id=$1 AND call_id=$2").bind(run).bind(call).fetch_one(&f.pool).await.unwrap()
}
async fn settled_events(f:&Fixture,run:Uuid)->Vec<Value> {
    sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='file_mutation_settled' ORDER BY id").bind(run).fetch_all(&f.pool).await.unwrap()
}
fn listed<'a>(checkouts:&'a Value,dir:&str)->&'a Value {
    checkouts.as_array().unwrap().iter().find(|c| c["dir"]==dir).unwrap()
}
/// A session attached to the simulated workspace with `ethereumdegen/reclipr` cloned.
async fn cloned(f:&mut Fixture,fake:&FakeBuildr)->(Uuid,RunRuntime) {
    let session=bound_session(f,fake).await;
    let(runtime,_)=runtime(f,session).await;
    let clone=completed(&runtime,"clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})).await;
    assert!(!clone.is_error,"{}",clone.content);
    (session,runtime)
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_cancelled_runs_applied_write_is_settled_and_its_changes_are_adopted_as_usual() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (session,runtime)=cloned(&mut f,&fake).await;
    // The holder's write got Buildr's 502 but had applied; its run was then cancelled.
    std::fs::write(fake.dir("reclipr").join("NOTES.md"),"holder notes\n").unwrap();
    let stale=ToolCall{id:"stale-write".into(),name:"write".into(),arguments:json!({"repo":"reclipr","path":"NOTES.md","content":"holder notes\n"})};
    let (holder,stale_run)=stale_holder(&f,&fake,"reclipr",&stale,"write",dispatching(&fake,"stale-write","write")).await;
    // Listings name the run to reconcile instead of calling the holder active.
    let (status,checkouts)=f.request("GET",&format!("/sessions/{session}/checkouts"),Some(&f.key),None).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{checkouts}");
    assert_eq!(listed(&checkouts,"reclipr")["lease"],json!({"session_id":holder,"holder":"unreconciled","run_id":stale_run}));
    // A write there reads the holder's file back first: applied, so the holder is idle
    // and its uncommitted change is offered for takeover as usual.
    let action=tool(&runtime,"mine","write",json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    match action {
        ToolAction::AwaitingInput(_) => {}
        ToolAction::Completed(result) => panic!("the takeover should await approval: {}", result.content),
    }
    let adoption:Value=sqlx::query_scalar("SELECT tool_call FROM approvals WHERE call_id='mine:adopt' AND status='pending'").fetch_one(&f.pool).await.unwrap();
    assert_eq!(adoption["arguments"]["previous"],json!(holder));
    let (state,result)=invocation(&f,stale_run,"stale-write").await;
    assert_eq!((state.as_str(),&result["disposition"],&result["content"]["state"],&result["is_error"]),("completed",&json!("remote_finished"),&json!("applied"),&json!(false)));
    let events=settled_events(&f,stale_run).await;
    assert_eq!(events.len(),1);
    assert_eq!((&events[0]["by"]["by"],&events[0]["dir"],&events[0]["sha256"]),(&json!("lease_check"),&json!("reclipr"),&json!(sha("holder notes\n"))));
    assert_eq!((execs(&fake,"write"),execs(&fake,"mutation_state")),(0,1),"read back once, never re-dispatched");
    let mut tx=f.pool.begin().await.unwrap();
    assert!(!store::has_unresolved(&mut tx,holder,None,None).await.unwrap());
    drop(tx);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_cancelled_runs_unapplied_write_is_settled_and_the_clean_lease_is_taken() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (session,runtime)=cloned(&mut f,&fake).await;
    // The holder's write got Buildr's 502 and never ran; its tree stayed clean. Its
    // checkpoint names the checkout (as dispatches do now), so no resolution is needed.
    let stale=ToolCall{id:"stale-write".into(),name:"write".into(),arguments:json!({"path":"NOTES.md","content":"holder notes\n"})};
    let mut checkpoint=dispatching(&fake,"stale-write","write");
    checkpoint["dir"]=json!("reclipr");
    let (holder,stale_run)=stale_holder(&f,&fake,"reclipr",&stale,"write",checkpoint).await;
    let mine=completed(&runtime,"mine","write",json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    assert!(!mine.is_error,"{}",mine.content);
    let lease:Option<Uuid>=sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'").bind(fake.workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(lease,Some(session),"the idle holder's clean lease moved to the writer");
    let (state,result)=invocation(&f,stale_run,"stale-write").await;
    assert_eq!((state.as_str(),&result["disposition"],&result["content"]["state"]),("completed",&json!("remote_not_started"),&json!("unapplied")));
    assert!(!fake.dir("reclipr").join("NOTES.md").exists(),"the stale write is never re-dispatched");
    assert_eq!(execs(&fake,"write"),1);
    assert_eq!(settled_events(&f,stale_run).await.len(),1);
    let mut tx=f.pool.begin().await.unwrap();
    assert!(!store::has_unresolved(&mut tx,holder,None,None).await.unwrap());
    drop(tx);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn reconcile_settles_a_cancelled_runs_unresolved_edit_and_its_context() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (_,_runtime)=cloned(&mut f,&fake).await;
    // The file holds neither the edit's result nor the original it expected.
    let stale=ToolCall{id:"stale-edit".into(),name:"edit".into(),arguments:json!({"repo":"reclipr","path":"README.md","expected_sha256":sha("original\n"),"old":"original","new":"edited"})};
    let (holder,stale_run)=stale_holder(&f,&fake,"reclipr",&stale,"write",dispatching(&fake,"stale-edit","edit")).await;
    // The holder's context carries the unknown result recorded when its run ended.
    let mut assistant=Message::text("assistant","");
    assistant.tool_calls=vec![stale.clone()];
    let unknown=ToolResult{content:json!({"error":"The originating run ended (cancelled) before this tool result was recorded."}),is_error:true,remote_job_id:None,disposition:Some("interrupted_remote_unknown".into())};
    let mut tool_message=Message::text("tool",serde_json::to_string(&unknown).unwrap());
    tool_message.tool_call_id=Some(stale.id.clone());tool_message.is_error=true;
    sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1").bind(holder).bind(serde_json::to_value(vec![assistant,tool_message]).unwrap()).execute(&f.pool).await.unwrap();

    let (status,run)=f.request("POST",&format!("/runs/{stale_run}/reconcile"),Some(&f.key),None).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{run}");
    assert_eq!(run["status"],"cancelled","reconciliation never restarts the run");
    let (state,result)=invocation(&f,stale_run,"stale-edit").await;
    assert_eq!((state.as_str(),&result["disposition"],&result["content"]["state"]),("completed",&json!("remote_unknown_settled"),&json!("unknown")));
    assert_eq!(result["content"]["sha256"],json!(sha("# ethereumdegen/reclipr\n")));
    assert!(result["content"]["error"].as_str().unwrap().contains("read the file before relying on it"),"{result}");
    let context:Value=sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(holder).fetch_one(&f.pool).await.unwrap();
    let replaced:ToolResult=serde_json::from_str(context[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(replaced.disposition.as_deref(),Some("remote_unknown_settled"),"the holder's next run is not parked on it");
    let events=settled_events(&f,stale_run).await;
    assert_eq!((events.len(),&events[0]["by"]["by"]),(1,&json!("reconcile")));
    let audit:Value=sqlx::query_scalar("SELECT data FROM audit_log WHERE action='remote_jobs_reconciled' AND resource_id=$1").bind(stale_run).fetch_one(&f.pool).await.unwrap();
    assert_eq!((&audit["settled_call_ids"],&audit["remaining_uncertainty"]),(&json!(["stale-edit"]),&json!(false)));
    assert_eq!(execs(&fake,"edit"),0);
    let (_,checkouts)=f.request("GET",&format!("/sessions/{holder}/checkouts"),Some(&f.key),None).await;
    assert_eq!(listed(&checkouts,"reclipr")["lease_session_id"],json!(holder));
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn an_unresolved_remote_build_job_stays_unreconciled_and_blocking() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (_,runtime)=cloned(&mut f,&fake).await;
    let build=ToolCall{id:"stale-build".into(),name:"build".into(),arguments:json!({"repo":"reclipr","cmd":"cargo build"})};
    let checkpoint=json!({"tool_call_id":"stale-build","workspace_id":fake.workspace,"job_id":Uuid::new_v4(),"kind":"build","phase":"polling"});
    let (holder,stale_run)=stale_holder(&f,&fake,"reclipr",&build,"shell",checkpoint).await;
    let listing=completed(&runtime,"list","repo_list",json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"],"reclipr")["lease"],json!({"session_id":holder,"holder":"unreconciled","run_id":stale_run}));
    let message=listing.content["message"].as_str().unwrap();
    assert!(message.contains(&format!("ethereumdegen/reclipr (session {holder}, run {stale_run})"))&&message.contains("use Resolve on its run")&&message.contains("Release lease"),"{message}");
    let shell=completed(&runtime,"shell","bash",json!({"repo":"app","cmd":"true"})).await;
    let refusal=shell.content["error"].as_str().unwrap();
    assert!(shell.is_error&&refusal.contains(&format!("unresolved remote operations in run {stale_run}"))&&refusal.contains("use Resolve on its run")&&refusal.contains("not Buildr's"),"{refusal}");
    let (state,_)=invocation(&f,stale_run,"stale-build").await;
    assert_eq!(state,"indeterminate","a remote job is never settled by a file read-back");
    assert!(settled_events(&f,stale_run).await.is_empty());
    assert_eq!(execs(&fake,"mutation_state"),0);
    drop(fake);f.cleanup().await;
}

fn hibernate(fake:&FakeBuildr,status:&str) {
    fake.state.lock().unwrap().status=status.into();
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_hibernated_workspace_settles_an_ended_runs_write_without_waking_or_reading_back() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (session,runtime)=cloned(&mut f,&fake).await;
    let stale=ToolCall{id:"stale-write".into(),name:"write".into(),arguments:json!({"repo":"reclipr","path":"NOTES.md","content":"holder notes\n"})};
    let (holder,stale_run)=stale_holder(&f,&fake,"reclipr",&stale,"write",dispatching(&fake,"stale-write","write")).await;
    // The bot workspace hibernated after the holder's run ended; execs are refused now.
    hibernate(&fake,"hibernated");
    let listing=completed(&runtime,"list","repo_list",json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"],"reclipr")["lease"],json!({"session_id":holder,"holder":"idle"}),"{}",listing.content);
    let (state,result)=invocation(&f,stale_run,"stale-write").await;
    assert_eq!((state.as_str(),&result["disposition"],&result["content"]["state"],&result["content"]["sha256"]),("completed",&json!("remote_unknown_settled"),&json!("unknown"),&Value::Null));
    assert_eq!(result["content"]["reason"],"workspace hibernated after the run ended");
    let events=settled_events(&f,stale_run).await;
    assert_eq!((events.len(),&events[0]["reason"],&events[0]["by"]["by"]),(1,&json!("workspace hibernated after the run ended"),&json!("lease_check")));
    assert!(fake.requests_to("POST","/wake").is_empty(),"settling never wakes the workspace");
    assert_eq!(execs(&fake,"mutation_state"),0,"no read-back");
    // Once the user wakes it, the next write there takes the (clean) lease as usual.
    hibernate(&fake,"ready");
    let mine=completed(&runtime,"mine","write",json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    assert!(!mine.is_error,"{}",mine.content);
    let lease:Option<Uuid>=sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'").bind(fake.workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(lease,Some(session));
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn reconcile_settles_file_mutations_on_a_hibernated_workspace() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (_,_runtime)=cloned(&mut f,&fake).await;
    let stale=ToolCall{id:"stale-write".into(),name:"write".into(),arguments:json!({"repo":"reclipr","path":"NOTES.md","content":"holder notes\n"})};
    let (holder,stale_run)=stale_holder(&f,&fake,"reclipr",&stale,"write",dispatching(&fake,"stale-write","write")).await;
    hibernate(&fake,"hibernated");
    let (status,run)=f.request("POST",&format!("/runs/{stale_run}/reconcile"),Some(&f.key),None).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{run}");
    let (state,result)=invocation(&f,stale_run,"stale-write").await;
    assert_eq!((state.as_str(),&result["disposition"],&result["content"]["reason"]),("completed",&json!("remote_unknown_settled"),&json!("workspace hibernated after the run ended")));
    let audit:Value=sqlx::query_scalar("SELECT data FROM audit_log WHERE action='remote_jobs_reconciled' AND resource_id=$1").bind(stale_run).fetch_one(&f.pool).await.unwrap();
    assert_eq!((&audit["settled_call_ids"],&audit["remaining_uncertainty"]),(&json!(["stale-write"]),&json!(false)));
    let mut tx=f.pool.begin().await.unwrap();
    assert!(!store::has_unresolved(&mut tx,holder,None,None).await.unwrap());
    drop(tx);
    assert!(fake.requests_to("POST","/wake").is_empty());
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_remote_build_job_on_a_hibernated_workspace_is_not_settled_by_hibernation() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (_,runtime)=cloned(&mut f,&fake).await;
    let build=ToolCall{id:"stale-build".into(),name:"build".into(),arguments:json!({"repo":"reclipr","cmd":"cargo build"})};
    let checkpoint=json!({"tool_call_id":"stale-build","workspace_id":fake.workspace,"job_id":Uuid::new_v4(),"kind":"build","phase":"polling"});
    let (holder,stale_run)=stale_holder(&f,&fake,"reclipr",&build,"shell",checkpoint).await;
    hibernate(&fake,"hibernated");
    let listing=completed(&runtime,"list","repo_list",json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"],"reclipr")["lease"],json!({"session_id":holder,"holder":"unreconciled","run_id":stale_run}));
    let (state,_)=invocation(&f,stale_run,"stale-build").await;
    assert_eq!(state,"indeterminate");
    assert!(settled_events(&f,stale_run).await.is_empty());
    drop(fake);f.cleanup().await;
}
