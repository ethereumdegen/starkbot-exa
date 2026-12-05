//! A write/edit whose outcome Buildr did not confirm is reconciled by reading the file
//! back through the runtime's journal, and the run continues: real PostgreSQL and the
//! loopback Buildr simulator with injected transient exec failures.
use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use serde_json::{Value,json};
use sha2::{Digest,Sha256};
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::{ExecFault,FakeBuildr};
use starkbot_core::{Policy,ToolCall,ToolResult};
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
