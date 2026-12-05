//! Adopting an orphaned checkout (dirty tree, free lease) only with the user's exact
//! approval, against real Postgres and the loopback Buildr simulator.
use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use axum::http::StatusCode;
use serde_json::{Value,json};
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::FakeBuildr;
use starkbot_core::{Permission,Policy,ToolCall,ToolResult};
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
/// A session attached to the simulated bot workspace whose project grants every
/// permission policy can grant, so only the adoption itself needs a human.
async fn granted_session(f:&mut Fixture,fake:&FakeBuildr)->Uuid {
    let session=f.session().await;
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1")
        .bind(session).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    f.bind_workspace(session,fake.workspace).await;
    sqlx::query("INSERT INTO project_settings(project_id,policy) VALUES($1,$2) ON CONFLICT(project_id) DO UPDATE SET policy=EXCLUDED.policy")
        .bind(f.project_id).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    f.controller_origin(&fake.url).await;
    let client=starkbot_buildr::BuildrClient::new(&fake.url,"fixture-key").unwrap();
    f.state.buildr=Some(client.clone());f.state.executor=Some(starkbot_buildr::ToolExecutor::new(client));
    session
}
/// Clones reclipr through the runtime (lease stays free), then leaves uncommitted changes
/// behind as a stale workspace checkpoint would: a modified and an untracked file.
async fn orphaned_checkout(runtime:&RunRuntime,fake:&FakeBuildr) {
    let cloned=act(runtime,&call("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"}))).await;
    assert!(matches!(&cloned,ToolAction::Completed(result) if !result.is_error));
    std::fs::write(fake.dir("reclipr").join("README.md"),"# resurrected edit\n").unwrap();
    std::fs::write(fake.dir("reclipr").join("stale.txt"),"left behind\n").unwrap();
}
fn call(id:&str,name:&str,arguments:Value)->ToolCall { ToolCall{id:id.into(),name:name.into(),arguments} }
fn write_notes()->ToolCall { call("w1","write",json!({"repo":"reclipr","path":"NOTES.md","content":"task notes\n"})) }
async fn act(runtime:&RunRuntime,call:&ToolCall)->ToolAction { runtime.tool(call,&CancellationToken::new()).await.unwrap() }
fn result(action:ToolAction)->ToolResult {
    match action { ToolAction::Completed(result)=>result, ToolAction::AwaitingInput(reason)=>panic!("unexpectedly paused: {reason}") }
}
async fn lease(f:&Fixture,fake:&FakeBuildr)->Option<Uuid> {
    sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'").bind(fake.workspace).fetch_one(&f.pool).await.unwrap()
}
async fn resolve(f:&Fixture,run:Uuid,approved:bool) {
    sqlx::query("UPDATE runs SET status='awaiting_input' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let id:Uuid=sqlx::query_scalar("SELECT id FROM approvals WHERE run_id=$1 AND status='pending'").bind(run).fetch_one(&f.pool).await.unwrap();
    let(status,body)=f.request("POST",&format!("/approvals/{id}/resolve"),Some(&f.key),Some(json!({"approved":approved}))).await;
    assert_eq!(status,StatusCode::OK,"{body}");
    sqlx::query("UPDATE runs SET status='running' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
}
/// The pending adoption request of `run`: it must name the checkout, its files and fingerprint.
async fn requested(f:&Fixture,run:Uuid)->Value {
    let tool_call:Value=sqlx::query_scalar("SELECT tool_call FROM approvals WHERE run_id=$1 AND call_id='w1:adopt' AND status='pending'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(tool_call["name"],"adopt_checkout");
    tool_call["arguments"].clone()
}

#[test]
fn checkout_adoption_is_never_granted_by_policy() {
    assert!(!Policy::requested().allows(&Permission::CheckoutAdoption));
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn approved_adoption_takes_the_lease_and_runs_the_call_with_a_review_notice() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    orphaned_checkout(&runtime,&fake).await;
    // Every policy permission is granted, yet adopting needs the human.
    assert!(matches!(act(&runtime,&write_notes()).await,ToolAction::AwaitingInput(reason) if reason.contains("adopt")));
    let request=requested(&f,run).await;
    assert_eq!(request["repo"],"ethereumdegen/reclipr");assert_eq!(request["dir"],"reclipr");assert_eq!(request["workspace_id"],json!(fake.workspace));
    assert_eq!(request["files"],json!([{"status":"M","path":"README.md"},{"status":"??","path":"stale.txt"}]));
    assert_eq!(request["files_total"],2);
    assert!(request["fingerprint"].as_str().is_some_and(|f| f.len()==64));
    assert_eq!(request["for_call"],json!({"id":"w1","name":"write"}));
    let permission:String=sqlx::query_scalar("SELECT permission FROM tool_invocations WHERE run_id=$1 AND call_id='w1:adopt'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(permission,"checkoutadoption");
    assert!(!fake.dir("reclipr").join("NOTES.md").exists(),"nothing runs before approval");
    assert_eq!(lease(&f,&fake).await,None);
    // Waiting again does not request a second approval.
    assert!(matches!(act(&runtime,&write_notes()).await,ToolAction::AwaitingInput(_)));

    resolve(&f,run,true).await;
    let wrote=result(act(&runtime,&write_notes()).await);
    assert!(!wrote.is_error,"{:?}",wrote.content);
    let adopted=&wrote.content["adopted_checkout"];
    assert_eq!(adopted["files"],request["files"]);
    assert!(adopted["notice"].as_str().unwrap().contains("git checkout --"),"{adopted}");
    assert_eq!(lease(&f,&fake).await,Some(session));
    assert_eq!(std::fs::read_to_string(fake.dir("reclipr").join("NOTES.md")).unwrap(),"task notes\n");
    assert_eq!(std::fs::read_to_string(fake.dir("reclipr").join("README.md")).unwrap(),"# resurrected edit\n","adopted changes are kept");
    let event:Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_adopted'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(event["repo"],"ethereumdegen/reclipr");assert_eq!(event["dir"],"reclipr");assert_eq!(event["previous"],Value::Null);
    assert_eq!(event["files"],request["files"]);
    let status:String=sqlx::query_scalar("SELECT status FROM approvals WHERE run_id=$1 AND call_id='w1:adopt'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(status,"consumed");
    // The holder keeps working on its now-owned tree without further approvals.
    let next=result(act(&runtime,&call("w2","write",json!({"repo":"reclipr","path":"MORE.md","content":"x\n"}))).await);
    assert!(!next.is_error&&next.content.get("adopted_checkout").is_none(),"{:?}",next.content);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn changes_after_the_request_refuse_adoption_and_keep_the_lease_free() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    orphaned_checkout(&runtime,&fake).await;
    assert!(matches!(act(&runtime,&write_notes()).await,ToolAction::AwaitingInput(_)));
    requested(&f,run).await;
    std::fs::write(fake.dir("reclipr").join("stale.txt"),"edited after the request\n").unwrap();
    resolve(&f,run,true).await;
    let refused=result(act(&runtime,&write_notes()).await);
    assert!(refused.is_error);
    assert!(refused.content["error"].as_str().unwrap().contains("changed since you approved"),"{:?}",refused.content);
    assert_eq!(lease(&f,&fake).await,None);
    assert!(!fake.dir("reclipr").join("NOTES.md").exists());
    let status:String=sqlx::query_scalar("SELECT status FROM approvals WHERE run_id=$1 AND call_id='w1:adopt'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(status,"expired");
    let adopted:i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_adopted'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(adopted,0);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn declined_adoption_changes_nothing_and_explains_why() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    orphaned_checkout(&runtime,&fake).await;
    assert!(matches!(act(&runtime,&write_notes()).await,ToolAction::AwaitingInput(_)));
    resolve(&f,run,false).await;
    let declined=result(act(&runtime,&write_notes()).await);
    assert!(declined.is_error);
    let message=declined.content["error"].as_str().unwrap();
    assert!(message.contains("declined") && message.contains("stay as they are"),"{message}");
    assert_eq!(lease(&f,&fake).await,None);
    assert!(!fake.dir("reclipr").join("NOTES.md").exists());
    assert_eq!(std::fs::read_to_string(fake.dir("reclipr").join("README.md")).unwrap(),"# resurrected edit\n");
    // The adoption request is no model tool call: no transcript entry belongs to it.
    let entries:i64=sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id=$1 AND message->>'tool_call_id'='w1:adopt'").bind(session).fetch_one(&f.pool).await.unwrap();
    assert_eq!(entries,0);
    let journal:String=sqlx::query_scalar("SELECT state FROM tool_invocations WHERE run_id=$1 AND call_id='w1'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(journal,"completed");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_lease_held_by_an_active_session_is_refused_without_an_adoption_request() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let holder=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    orphaned_checkout(&runtime,&fake).await;
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'")
        .bind(fake.workspace).bind(holder).execute(&f.pool).await.unwrap();
    let holder_run=Uuid::new_v4();f.running_run(holder,holder_run,1).await;
    for (index,status) in ["running","awaiting_input"].into_iter().enumerate() {
        sqlx::query("UPDATE runs SET status=$2 WHERE id=$1").bind(holder_run).bind(status).execute(&f.pool).await.unwrap();
        let refused=result(act(&runtime,&call(&format!("w{index}"),"write",json!({"repo":"reclipr","path":"NOTES.md","content":"x\n"}))).await);
        assert!(refused.is_error);
        assert!(refused.content["error"].as_str().unwrap().contains(&holder.to_string()),"{:?}",refused.content);
        for (name,cmd) in [("bash","ls"),("test","true")] {
            let shell=result(act(&runtime,&call(&format!("{name}{index}"),name,json!({"repo":"app","cmd":cmd}))).await);
            let message=shell.content["error"].as_str().unwrap();
            assert!(shell.is_error&&message.contains(&holder.to_string())&&message.contains("active session"),"{status} {name}: {message}");
        }
    }
    let approvals:i64=sqlx::query_scalar("SELECT count(*) FROM approvals WHERE run_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(approvals,0);
    assert_eq!(lease(&f,&fake).await,Some(holder));
    let reclaimed:i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_lease_reclaimed'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(reclaimed,0);
    drop(fake);f.cleanup().await;
}

/// An idle holder (no queued, running or awaiting-input run, no unresolved effects).
async fn idle_holder(f:&Fixture,fake:&FakeBuildr,holder:Uuid,dir:&str) {
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir=$3")
        .bind(fake.workspace).bind(holder).bind(dir).execute(&f.pool).await.unwrap();
    let finished=Uuid::new_v4();f.running_run(holder,finished,1).await;
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1").bind(finished).execute(&f.pool).await.unwrap();
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn an_idle_holders_clean_lease_no_longer_blocks_shell_and_is_reclaimed() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let holder=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    let cloned=result(act(&runtime,&call("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error,"{:?}",cloned.content);
    idle_holder(&f,&fake,holder,"reclipr").await;
    let ran=result(act(&runtime,&call("b1","bash",json!({"repo":"app","cmd":"ls"}))).await);
    assert!(!ran.is_error,"{:?}",ran.content);
    assert_eq!(lease(&f,&fake).await,None,"the idle clean lease was released");
    let event:serde_json::Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_reclaimed'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(event["previous"],json!(holder));assert_eq!(event["dir"],"reclipr");assert_eq!(event["repo"],"ethereumdegen/reclipr");
    // A clean lease held by an idle session also transfers to a mutating call there.
    idle_holder(&f,&fake,holder,"reclipr").await;
    let wrote=result(act(&runtime,&write_notes()).await);
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(lease(&f,&fake).await,Some(session));
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn an_idle_holders_dirty_checkout_is_taken_over_only_with_approval() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let holder=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    orphaned_checkout(&runtime,&fake).await;
    idle_holder(&f,&fake,holder,"reclipr").await;
    // Its uncommitted changes do not block shell elsewhere (nothing is taken over).
    let shell=result(act(&runtime,&call("b1","bash",json!({"repo":"app","cmd":"ls"}))).await);
    assert!(!shell.is_error&&shell.content.get("warning").is_none(),"{:?}",shell.content);
    assert_eq!(lease(&f,&fake).await,Some(holder));
    assert!(matches!(act(&runtime,&write_notes()).await,ToolAction::AwaitingInput(reason) if reason.contains("take over")&&reason.contains(&holder.to_string())));
    let request=requested(&f,run).await;
    assert_eq!(request["previous"],json!(holder));
    assert_eq!(lease(&f,&fake).await,Some(holder));
    resolve(&f,run,true).await;
    let wrote=result(act(&runtime,&write_notes()).await);
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert!(wrote.content["adopted_checkout"]["notice"].as_str().unwrap().contains(&holder.to_string()));
    assert_eq!(lease(&f,&fake).await,Some(session));
    let event:serde_json::Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_adopted'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(event["previous"],json!(holder));
    drop(fake);f.cleanup().await;
}

/// A `test` call in this session's own checkout reaches every directory of the shared
/// workspace: an idle holder's uncommitted changes elsewhere must not block it, and a
/// change to them by the call is flagged in its journaled result and as an event.
#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn an_idle_holders_dirty_checkout_does_not_block_shell_elsewhere_and_changes_to_it_are_flagged() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let holder=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    orphaned_checkout(&runtime,&fake).await;
    idle_holder(&f,&fake,holder,"reclipr").await;
    let modified=|f:&Fixture| {
        let pool=f.pool.clone();
        async move { sqlx::query_scalar::<_,Value>("SELECT data FROM events WHERE run_id=$1 AND kind='foreign_checkout_modified' ORDER BY id").bind(run).fetch_all(&pool).await.unwrap() }
    };
    // Unchanged: the test runs with no warning and no event; nothing is taken over.
    let tested=result(act(&runtime,&call("t1","test",json!({"repo":"app","cmd":"echo ok > result.txt"}))).await);
    assert!(!tested.is_error&&tested.content.get("warning").is_none(),"{:?}",tested.content);
    assert_eq!(std::fs::read_to_string(fake.dir("app").join("result.txt")).unwrap(),"ok\n","the test ran in app");
    assert!(modified(&f).await.is_empty());
    assert_eq!(lease(&f,&fake).await,Some(holder));
    let approvals:i64=sqlx::query_scalar("SELECT count(*) FROM approvals WHERE run_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(approvals,0);
    // A failing test that changes the idle holder's tree: still its own result, plus a warning and the event.
    let tested=result(act(&runtime,&call("t2","test",json!({"repo":"app","cmd":"echo touched >> ../reclipr/stale.txt; exit 3"}))).await);
    assert!(tested.is_error&&tested.content["exit_code"]==3,"{:?}",tested.content);
    let warning=tested.content["warning"].as_str().unwrap();
    assert!(warning.contains("WARNING")&&warning.contains("ethereumdegen/reclipr")&&warning.contains(&holder.to_string())&&warning.contains("never modify other checkouts from shell"),"{warning}");
    let events=modified(&f).await;
    assert_eq!(events.len(),1,"{events:?}");
    let event=&events[0];
    assert_eq!((&event["repo"],&event["dir"],&event["holder"],&event["tool_call_id"]),(&json!("ethereumdegen/reclipr"),&json!("reclipr"),&json!(holder),&json!("t2")));
    let (before,after)=(event["before"].as_str().unwrap(),event["after"].as_str().unwrap());
    assert!(before.len()==64&&after.len()==64&&before!=after,"{event}");
    // The journal keeps the warning with the completed result.
    let (checkpoint,journaled):(Value,Value)=sqlx::query_as("SELECT checkpoint,result FROM tool_invocations WHERE run_id=$1 AND call_id='t2'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!((&checkpoint["result"]["content"]["warning"],&journaled["content"]["warning"]),(&json!(warning),&json!(warning)),"{journaled}");
    // bash is watched the same way; the next call compares against the tree as it is now.
    let ran=result(act(&runtime,&call("b1","bash",json!({"repo":"app","cmd":"rm ../reclipr/stale.txt"}))).await);
    assert!(!ran.is_error&&ran.content["warning"].as_str().unwrap().contains("ethereumdegen/reclipr"),"{:?}",ran.content);
    let events=modified(&f).await;
    assert_eq!((events.len(),&events[1]["before"]),(2,&json!(after)));
    assert_eq!(lease(&f,&fake).await,Some(holder),"detection never takes the lease");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn taking_over_an_idle_holders_checkout_refuses_after_fingerprint_drift() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let holder=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    orphaned_checkout(&runtime,&fake).await;
    idle_holder(&f,&fake,holder,"reclipr").await;
    assert!(matches!(act(&runtime,&write_notes()).await,ToolAction::AwaitingInput(_)));
    std::fs::write(fake.dir("reclipr").join("stale.txt"),"changed after the request\n").unwrap();
    resolve(&f,run,true).await;
    let refused=result(act(&runtime,&write_notes()).await);
    assert!(refused.is_error&&refused.content["error"].as_str().unwrap().contains("changed since you approved"),"{:?}",refused.content);
    assert_eq!(lease(&f,&fake).await,Some(holder),"the previous holder keeps its lease");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn an_idle_sessions_app_lease_keeps_its_rules() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let holder=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    let cloned=result(act(&runtime,&call("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error,"{:?}",cloned.content);
    idle_holder(&f,&fake,holder,"app").await;
    // app has no git history to fingerprint, so a change by shell could not be detected.
    for (name,cmd) in [("bash","ls"),("test","true")] {
        let shell=result(act(&runtime,&call(&format!("{name}1"),name,json!({"repo":"reclipr","cmd":cmd}))).await);
        let message=shell.content["error"].as_str().unwrap();
        assert!(shell.is_error&&message.contains(&holder.to_string())&&message.contains("idle session")&&message.contains("could not be detected"),"{name}: {message}");
    }
    let write=result(act(&runtime,&call("w2","write",json!({"repo":"app","path":"x.txt","content":"x\n"}))).await);
    assert!(write.is_error&&write.content["error"].as_str().unwrap().contains("no git history"),"{:?}",write.content);
    let app:Option<Uuid>=sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='app'").bind(fake.workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(app,Some(holder));
    let approvals:i64=sqlx::query_scalar("SELECT count(*) FROM approvals WHERE run_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(approvals,0);
    let listed=result(act(&runtime,&call("list","repo_list",json!({}))).await);
    let message=listed.content["message"].as_str().unwrap();
    assert!(message.contains("app checkout is held by an idle session")&&!message.contains("idle sessions (app)"),"{message}");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn checkout_listings_show_whether_another_sessions_lease_holder_is_idle_or_active() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (holder,newcomer)=(f.session().await,f.session().await);
    let session=granted_session(&mut f,&fake).await;
    let(own,own_run)=runtime(&f,session).await;
    let cloned=result(act(&own,&call("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error,"{:?}",cloned.content);
    let reclipr=|listing:&Value| listing["checkouts"].as_array().unwrap().iter().find(|c| c["dir"]=="reclipr").cloned().unwrap();
    // An idle holder: its last run finished.
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'")
        .bind(fake.workspace).bind(holder).execute(&f.pool).await.unwrap();
    let holder_run=Uuid::new_v4();f.running_run(holder,holder_run,1).await;
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1").bind(holder_run).execute(&f.pool).await.unwrap();
    let listed=result(act(&own,&call("list1","repo_list",json!({}))).await);
    assert_eq!(reclipr(&listed.content)["lease"],json!({"session_id":holder,"holder":"idle"}));
    assert_eq!(reclipr(&listed.content)["lease_session_id"],json!(holder),"existing fields are kept");
    let message=listed.content["message"].as_str().unwrap();
    assert!(message.contains("idle sessions (ethereumdegen/reclipr) do not block")&&!message.contains("active sessions"),"{message}");
    assert!(message.contains("do not block shell")&&message.contains("never modify those checkouts from shell")&&!message.contains("app checkout is held"),"{message}");
    // While the holder's run is running it is active.
    sqlx::query("UPDATE runs SET status='running' WHERE id=$1").bind(holder_run).execute(&f.pool).await.unwrap();
    let listed=result(act(&own,&call("list2","repo_list",json!({}))).await);
    assert_eq!(reclipr(&listed.content)["lease"],json!({"session_id":holder,"holder":"active"}));
    assert!(listed.content["message"].as_str().unwrap().contains("Active holders block"));
    // The current session's own lease, and free leases, carry no holder state or message.
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'")
        .bind(fake.workspace).bind(session).execute(&f.pool).await.unwrap();
    let listed=result(act(&own,&call("list3","repo_list",json!({}))).await);
    assert_eq!(reclipr(&listed.content)["lease_session_id"],json!(session));
    assert!(listed.content["checkouts"].as_array().unwrap().iter().all(|c| c.get("lease").is_none()),"{:?}",listed.content);
    assert!(listed.content.get("message").is_none());
    // Another session attaching once every run finished sees the idle holder in the
    // workspace_create result.
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'")
        .bind(fake.workspace).bind(holder).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1 OR id=$2").bind(holder_run).bind(own_run).execute(&f.pool).await.unwrap();
    let(attacher,_)=runtime(&f,newcomer).await;
    let attached=result(act(&attacher,&call("attach","workspace_create",json!({}))).await);
    assert!(!attached.is_error,"{:?}",attached.content);
    assert_eq!(reclipr(&attached.content)["lease"],json!({"session_id":holder,"holder":"idle"}));
    assert!(attached.content["message"].as_str().unwrap().contains("asks the user's approval to take them over"));
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn adopting_a_dirty_tree_keeps_its_head_and_says_where_it_stands() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let holder=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    let cloned=result(act(&runtime,&call("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error,"{:?}",cloned.content);
    // The idle holder left one unmerged commit on its branch, plus uncommitted work.
    let theirs=format!("starkbot/{holder}");
    fake.git("reclipr",&["switch","--quiet","-c",&theirs]);
    std::fs::write(fake.dir("reclipr").join("theirs.txt"),"committed\n").unwrap();
    fake.git("reclipr",&["add","-A"]);
    fake.git("reclipr",&["-c","user.name=t","-c","user.email=t@x","commit","--quiet","-m","Their unmerged work"]);
    std::fs::write(fake.dir("reclipr").join("README.md"),"# uncommitted\n").unwrap();
    let head=fake.git("reclipr",&["rev-parse","HEAD"]);
    idle_holder(&f,&fake,holder,"reclipr").await;
    assert!(matches!(act(&runtime,&write_notes()).await,ToolAction::AwaitingInput(_)));
    resolve(&f,run,true).await;
    let wrote=result(act(&runtime,&write_notes()).await);
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),theirs,"adoption changes no branch");
    assert_eq!(fake.git("reclipr",&["rev-parse","HEAD"]),head,"adoption changes no HEAD");
    let adopted=&wrote.content["adopted_checkout"];
    let notice=adopted["notice"].as_str().unwrap();
    assert!(notice.contains(&format!("branch {theirs} at {head}"))&&notice.contains("1 commit(s) ahead of and 0 behind origin/main"),"{notice}");
    assert_eq!(adopted["base"],json!({"base":"origin/main","known":true,"ahead":1,"behind":0}));
    assert!(wrote.content.get("checkout_synced").is_none()&&fake.requests_to("POST","/git").is_empty(),"a dirty adoption never syncs");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_failed_base_fetch_refuses_the_call_and_leaves_the_lease_free() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    let cloned=result(act(&runtime,&call("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error,"{:?}",cloned.content);
    fake.state.lock().unwrap().pull_failure=Some("fatal: unable to access github.com".into());
    let refused=result(act(&runtime,&write_notes()).await);
    let message=refused.content["error"].as_str().unwrap();
    assert!(refused.is_error&&message.contains("could not update ethereumdegen/reclipr")&&message.contains("origin/main; retry"),"{message}");
    assert!(!fake.dir("reclipr").join("NOTES.md").exists());
    assert_eq!(lease(&f,&fake).await,None,"the lease is released so the next call syncs again");
    let released:i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_lease_released'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(released,1);
    // Once the fetch works, the retried call syncs and writes.
    fake.state.lock().unwrap().pull_failure=None;
    let wrote=result(act(&runtime,&call("w2","write",json!({"repo":"reclipr","path":"NOTES.md","content":"task notes\n"}))).await);
    assert!(!wrote.is_error&&wrote.content["checkout_synced"]["base"]=="origin/main","{:?}",wrote.content);
    assert_eq!(lease(&f,&fake).await,Some(session));
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_returning_session_continues_on_its_own_branch() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let other=f.session().await;
    let session=granted_session(&mut f,&fake).await;
    let(runtime,_)=runtime(&f,session).await;
    let cloned=result(act(&runtime,&call("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error,"{:?}",cloned.content);
    assert!(!result(act(&runtime,&write_notes()).await).is_error);
    let committed=result(act(&runtime,&call("c1","git",json!({"op":"commit","message":"Mine","repo":"reclipr"}))).await);
    assert!(!committed.is_error,"{:?}",committed.content);
    let mine=format!("starkbot/{session}");
    // Another (now idle) session took the clean tree to its fresh base meanwhile.
    fake.git("reclipr",&["switch","--quiet","--detach","origin/main"]);
    idle_holder(&f,&fake,other,"reclipr").await;
    let wrote=result(act(&runtime,&call("w2","write",json!({"repo":"reclipr","path":"MORE.md","content":"more\n"}))).await);
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),mine);
    assert_eq!(fake.git("reclipr",&["log","-1","--format=%s"]),"Mine");
    assert!(wrote.content.get("checkout_synced").is_none());
    assert_eq!(lease(&f,&fake).await,Some(session));
    drop(fake);f.cleanup().await;
}
