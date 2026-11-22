use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use axum::{Router,Json,http::StatusCode,routing::{get,post}};
use serde_json::{Value,json};
use sqlx::Row;
use starkbot_agent::{Runtime,ToolAction};
use starkbot_core::{Message,Policy,ToolCall};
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
fn publication_call()->ToolCall {
    ToolCall{id:"publish-approved-source".into(),name:"publish_repository".into(),arguments:json!({
        "installation_id":42,"name":"published-app","visibility":"private","description":"Approved app",
        "commit_message":"Publish reviewed source","expected_snapshot":"a".repeat(64)})}
}
async fn empty_session(f:&Fixture,workspace:Uuid)->Uuid {
    let session=f.session().await;
    sqlx::query("UPDATE sessions SET repo='',branch=NULL,workspace_id=$2,policy=$3 WHERE id=$1")
        .bind(session).bind(workspace).bind(serde_json::to_value(Policy::requested()).unwrap())
        .execute(&f.pool).await.unwrap();
    session
}
async fn approve(f:&Fixture,run:Uuid,approved:bool) {
    sqlx::query("UPDATE runs SET status='awaiting_input' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let id:Uuid=sqlx::query_scalar("SELECT id FROM approvals WHERE run_id=$1 AND status='pending'")
        .bind(run).fetch_one(&f.pool).await.unwrap();
    let(status,body)=f.request("POST",&format!("/approvals/{id}/resolve"),Some(&f.key),Some(json!({"approved":approved}))).await;
    assert_eq!(status,StatusCode::OK,"{body}");
    sqlx::query("UPDATE runs SET status='running' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
}
#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn publication_always_requests_exact_approval_and_denial_leaves_no_transition() {
    let f=Fixture::new().await;let workspace=Uuid::new_v4();let session=empty_session(&f,workspace).await;
    let(runtime,run)=runtime(&f,session).await;let call=publication_call();
    let mut message=Message::text("assistant","");message.tool_calls.push(call.clone());runtime.save_message(&message).await.unwrap();
    assert!(matches!(runtime.tool(&call,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let pending=sqlx::query("SELECT tool_call,binding FROM approvals WHERE run_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(pending.get::<Value,_>("tool_call")["arguments"],call.arguments);
    let binding:Value=pending.get("binding");assert_eq!(binding["workspace_id"],json!(workspace));
    assert_eq!(binding["source_dir"],"app");assert_eq!(binding["owned_publication_branch"],format!("starkbot/{session}"));
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM session_publications WHERE session_id=$1")
        .bind(session).fetch_one(&f.pool).await.unwrap();assert_eq!(count,0,"approval must precede source preparation");
    approve(&f,run,false).await;
    match runtime.tool(&call,&CancellationToken::new()).await.unwrap() {
        ToolAction::Completed(result)=>assert!(result.is_error),_=>panic!("denial must complete without remote effects")
    }
    let binding=runtime.binding().await.unwrap();assert!(binding.repo.is_empty());assert_eq!(binding.branch,None);assert_eq!(binding.workspace_id,Some(workspace));
    let mut tx=runtime.fence.transaction().await.unwrap();assert!(!store::has_unresolved(&mut tx,session,None,None).await.unwrap());tx.commit().await.unwrap();
    f.cleanup().await;
}
#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn verified_publication_atomically_refreshes_same_runtime_and_preserves_context_defaults() {
    let mut f=Fixture::new().await;let workspace=Uuid::new_v4();let session=empty_session(&f,workspace).await;
    sqlx::query("UPDATE projects SET source_kind='empty',repo=NULL WHERE id=$1")
        .bind(f.project_id).execute(&f.pool).await.unwrap();
    let owner=Uuid::new_v4();let publication_id=Uuid::new_v4();let operation=Uuid::new_v4();
    let branch=format!("starkbot/{session}");let sha="b".repeat(40);
    let publication=json!({"id":publication_id,"workspace_id":workspace,"dir":"app","status":"succeeded",
        "repo_full_name":"owner/published-app","repository_id":321,"html_url":"https://github.com/owner/published-app",
        "branch":branch,"expected_head":sha,"observed_remote_sha":sha});
    let result=publication.clone();let inspected_branch=branch.clone();
    let controller=Router::new()
        .route("/api/v1/whoami",get(move||async move{Json(json!({"sub":owner}))}))
        .route(&format!("/api/v1/workspaces/{workspace}"),get(move||async move{Json(json!({"id":workspace,"user_id":owner,"status":"ready","repo_full_name":"owner/published-app"}))}))
        .route(&format!("/api/v1/workspaces/{workspace}/repos"),get(move||async move{Json(json!([{"workspace_id":workspace,"dir":"app","repo_full_name":"owner/published-app"}]))}))
        .route(&format!("/api/v1/workspaces/{workspace}/publications/{publication_id}"),get(move||{let result=result.clone();async move{Json(result)}}))
        .route(&format!("/api/v1/workspaces/{workspace}/exec"),post(move||{let branch=inspected_branch.clone();async move{Json(json!({"exit_code":0,"output":format!("\n__STARKBOT_HELPER_RESULT__{}\n",json!({"ok":true,"data":{"root":"/workspace/app","repo":"owner/published-app","branch":branch}}))}))}}));
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let address=listener.local_addr().unwrap();
    let server=tokio::spawn(async move{axum::serve(listener,controller).await.unwrap()});
    f.controller_origin(&format!("http://{address}")).await;
    let client=starkbot_buildr::BuildrClient::new(&format!("http://{address}"),"fixture-key").unwrap();
    f.state.buildr=Some(client.clone());f.state.executor=Some(starkbot_buildr::ToolExecutor::new(client));
    let(runtime,run)=runtime(&f,session).await;
    let call=publication_call();let mut arguments=call.arguments.clone();
    // The executor's typed serialization normalizes optional/default arguments.
    arguments["description"]=json!("Approved app");
    let state=json!({"phase":"publication","stage":"observing","operation_id":operation,
        "workspace_id":workspace,"branch":branch,"expected_head":sha,"arguments":arguments,
        "publication":publication});
    sqlx::query("INSERT INTO session_publications(project_id,session_id,workspace_id,operation_id,integration_id,integration_version,state) VALUES($1,$2,$3,$4,$5,1,$6)")
        .bind(f.project_id).bind(session).bind(workspace).bind(operation).bind(f.buildr_id).bind(state).execute(&f.pool).await.unwrap();
    let before=sqlx::query("SELECT provider,model,context FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    let default_before:Value=sqlx::query_scalar("SELECT to_jsonb(p) FROM projects p WHERE id=$1").bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    assert!(matches!(runtime.tool(&call,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    approve(&f,run,true).await;
    match runtime.tool(&call,&CancellationToken::new()).await.unwrap(){ToolAction::Completed(result)=>assert!(!result.is_error,"{result:?}"),_=>panic!("verified publication should complete")}
    assert!(runtime.session.repo.is_empty(),"test must retain the original cached Session");
    let fresh=runtime.binding().await.unwrap();assert_eq!(fresh.repo,"owner/published-app");assert_eq!(fresh.branch,Some(branch));assert_eq!(fresh.workspace_id,Some(workspace));
    let after=sqlx::query("SELECT provider,model,context FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    for column in ["provider","model"]{assert_eq!(before.get::<Option<String>,_>(column),after.get::<Option<String>,_>(column));}
    assert_eq!(before.get::<Option<Value>,_>("context"),after.get::<Option<Value>,_>("context"));
    let default_after:Value=sqlx::query_scalar("SELECT to_jsonb(p) FROM projects p WHERE id=$1").bind(f.project_id).fetch_one(&f.pool).await.unwrap();assert_eq!(default_before,default_after);
    let state:Value=sqlx::query_scalar("SELECT state FROM session_publications WHERE session_id=$1").bind(session).fetch_one(&f.pool).await.unwrap();assert_eq!(state["stage"],"succeeded");
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1")
        .bind(run).execute(&f.pool).await.unwrap();
    let(status,next)=f.request("POST",&format!("/sessions/{session}/messages"),Some(&f.key),
        Some(json!({"message":"Continue editing the repository published in this session"}))).await;
    assert_eq!(status,StatusCode::ACCEPTED,"a verified session publication must authorize the next turn: {next}");
    let row=sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session).fetch_one(&f.pool).await.unwrap();
    let mut published=store::session(&row).unwrap();
    published.repo="owner/unapproved".into();
    assert!(crate::integrations::state_for_session(&f.state,&published).await.is_err(),
        "publication must not authorize another repository");
    published.repo="owner/published-app".into();
    published.id=Uuid::new_v4();
    assert!(crate::integrations::state_for_session(&f.state,&published).await.is_err(),
        "another session cannot inherit the publication receipt");
    published.id=session;
    published.branch=Some("starkbot/another-session".into());
    assert!(crate::integrations::state_for_session(&f.state,&published).await.is_err(),
        "publication must not authorize a different branch");
    published.branch=Some(format!("starkbot/{session}"));
    sqlx::query("UPDATE session_publications SET state=jsonb_set(state,'{stage}','\"observing\"') WHERE session_id=$1")
        .bind(session).execute(&f.pool).await.unwrap();
    assert!(crate::integrations::state_for_session(&f.state,&published).await.is_err(),
        "an unfinished publication is not source-binding authority");
    server.abort();f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn cancelled_publication_retains_recoverable_transition_without_poisoning_new_turns() {
    let f=Fixture::new().await;let workspace=Uuid::new_v4();let session=empty_session(&f,workspace).await;
    let requested = Policy { allow_provision:false, ..Policy::requested() };
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1")
        .bind(session).bind(serde_json::to_value(requested).unwrap())
        .execute(&f.pool).await.unwrap();
    let(runtime,run)=runtime(&f,session).await;let call=publication_call();
    let mut message=Message::text("assistant","");message.tool_calls.push(call.clone());runtime.save_message(&message).await.unwrap();
    assert!(matches!(runtime.tool(&call,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let operation=Uuid::new_v4();
    let state=json!({"phase":"publication","stage":"preparing","operation_id":operation,"workspace_id":workspace,
        "branch":format!("starkbot/{session}"),"arguments":call.arguments});
    sqlx::query("INSERT INTO session_publications(project_id,session_id,workspace_id,operation_id,integration_id,integration_version,state) VALUES($1,$2,$3,$4,$5,1,$6)")
        .bind(f.project_id).bind(session).bind(workspace).bind(operation).bind(f.buildr_id).bind(&state).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE tool_invocations SET state='started',checkpoint=$3 WHERE run_id=$1 AND call_id=$2")
        .bind(run).bind(&call.id).bind(state).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE runs SET status='cancelled' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    store::repair_terminal_tools(&mut tx,session).await.unwrap();
    assert!(!store::has_unresolved(&mut tx,session,None,None).await.unwrap(),"durable publication recovery must not require blindly replaying an orphaned mutation");
    tx.commit().await.unwrap();
    let transition:Value=sqlx::query_scalar("SELECT state FROM session_publications WHERE session_id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    assert_eq!(transition["operation_id"],json!(operation));
    let journal=sqlx::query("SELECT state,result FROM tool_invocations WHERE run_id=$1 AND call_id=$2").bind(run).bind(&call.id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(journal.get::<String,_>("state"),"completed");
    assert_eq!(journal.get::<Value,_>("result")["disposition"],"blocked_dependency");
    let(status,body)=f.request("POST",&format!("/sessions/{session}/release-workspace"),Some(&f.key),Some(json!({}))).await;
    assert_eq!(status,StatusCode::CONFLICT,"{body}");
    let (continued, _) = self::runtime(&f,session).await;
    let wake = ToolCall { id:"wake-preserved-publication".into(),
        name:"workspace_wake".into(), arguments:json!({}) };
    let mut message = Message::text("assistant","");
    message.tool_calls.push(wake.clone());
    continued.save_message(&message).await.unwrap();
    assert!(matches!(continued.tool(&wake,&CancellationToken::new()).await.unwrap(),
        ToolAction::AwaitingInput(_)));
    assert_eq!(continued.binding().await.unwrap().workspace_id,Some(workspace));
    f.cleanup().await;
}
