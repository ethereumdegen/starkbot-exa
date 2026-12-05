//! Auto mode: a member's standing approval lets the session's requested permissions run
//! without per-call approval, against real Postgres and the loopback Buildr simulator.
use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use axum::http::StatusCode;
use serde_json::{Value,json};
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::FakeBuildr;
use starkbot_core::{Policy,ToolCall};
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
/// A session requesting every permission on the simulated bot workspace, in a project whose
/// policy grants none: without auto mode every mutation needs an exact-action approval.
async fn ungranted_session(f:&mut Fixture,fake:&FakeBuildr)->Uuid {
    let session=f.session().await;
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1")
        .bind(session).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    f.bind_workspace(session,fake.workspace).await;
    f.controller_origin(&fake.url).await;
    let client=starkbot_buildr::BuildrClient::new(&fake.url,"fixture-key").unwrap();
    f.state.buildr=Some(client.clone());f.state.executor=Some(starkbot_buildr::ToolExecutor::new(client));
    session
}
fn write(id:&str,path:&str)->ToolCall { ToolCall{id:id.into(),name:"write".into(),arguments:json!({"repo":"app","path":path,"content":"x\n"})} }
async fn act(runtime:&RunRuntime,call:&ToolCall)->ToolAction { runtime.tool(call,&CancellationToken::new()).await.unwrap() }
async fn pending(f:&Fixture,run:Uuid,call:&str)->bool {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=$1 AND call_id=$2 AND status='pending')")
        .bind(run).bind(call).fetch_one(&f.pool).await.unwrap()
}
async fn set_auto(f:&Fixture,key:&str,session:Uuid,on:bool)->Value {
    let(status,body)=f.request("PATCH",&format!("/sessions/{session}"),Some(key),Some(json!({"auto_approve":on}))).await;
    assert_eq!(status,StatusCode::OK,"{body}");
    body
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn auto_mode_runs_requested_permissions_as_the_enablers_standing_approval() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=ungranted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;

    // Off: the write waits for an exact-action approval.
    assert!(matches!(act(&runtime,&write("asked","asked.txt")).await,ToolAction::AwaitingInput(_)));
    assert!(pending(&f,run,"asked").await);

    // On (enabled by a member): later writes run without approval and are attributed to them.
    let member=f.actor(f.project_id,"member","control").await;
    assert_eq!(set_auto(&f,&member.key,session,true).await["auto_approve"],true);
    match act(&runtime,&write("auto","auto.txt")).await {
        ToolAction::Completed(result)=>assert!(!result.is_error,"{:?}",result.content),
        ToolAction::AwaitingInput(reason)=>panic!("auto mode still asked: {reason}"),
    }
    assert!(fake.dir("app").join("auto.txt").exists());
    assert!(!pending(&f,run,"auto").await);
    let event:Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='tool_auto_approved'")
        .bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(event["tool_call_id"],"auto");assert_eq!(event["permission"],"write");
    assert_eq!(event["approved_by"],json!(member.user_id));

    // A request made before auto mode still needs its human decision.
    assert!(matches!(act(&runtime,&write("asked","asked.txt")).await,ToolAction::AwaitingInput(_)));
    assert!(!fake.dir("app").join("asked.txt").exists());

    // Revoking the enabler's credential ends the standing approval.
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE id=$1").bind(member.key_id).execute(&f.pool).await.unwrap();
    assert!(matches!(act(&runtime,&write("revoked","revoked.txt")).await,ToolAction::AwaitingInput(_)));
    assert!(!fake.dir("app").join("revoked.txt").exists());

    // Re-enabled by a current member, then turned off: asking resumes.
    set_auto(&f,&f.key,session,true).await;
    assert!(matches!(act(&runtime,&write("again","again.txt")).await,ToolAction::Completed(_)));
    assert_eq!(set_auto(&f,&f.key,session,false).await["auto_approve"],false);
    assert!(matches!(act(&runtime,&write("off","off.txt")).await,ToolAction::AwaitingInput(_)));
    assert!(!fake.dir("app").join("off.txt").exists());

    // Auto mode only covers permissions the session requested.
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let(status,body)=f.request("PATCH",&format!("/sessions/{session}"),Some(&f.key),
        Some(json!({"auto_approve":true,"policy":Policy{allow_write:false,..Policy::requested()}}))).await;
    assert_eq!(status,StatusCode::OK,"{body}");
    let(narrowed,run)=self::runtime(&f,session).await;
    assert!(matches!(act(&narrowed,&write("unrequested","unrequested.txt")).await,ToolAction::AwaitingInput(_)));
    assert!(pending(&f,run,"unrequested").await);

    // Viewers cannot enable it.
    let viewer=f.actor(f.project_id,"viewer","read").await;
    let(status,_)=f.request("PATCH",&format!("/sessions/{session}"),Some(&viewer.key),Some(json!({"auto_approve":true}))).await;
    assert_eq!(status,StatusCode::FORBIDDEN);
    drop(fake);f.cleanup().await;
}
