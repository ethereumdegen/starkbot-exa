use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use axum::http::StatusCode;
use serde_json::{Value,json};
use sqlx::Row;
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::FakeBuildr;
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
async fn finish(f:&Fixture,run:Uuid) {
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
}
fn publication_call(snapshot:&str)->ToolCall {
    ToolCall{id:"publish-approved-source".into(),name:"publish_repository".into(),arguments:json!({
        "repo":"app","installation_id":42,"name":"published-app","visibility":"private","description":"Approved app",
        "commit_message":"Publish reviewed source","expected_snapshot":snapshot})}
}
/// A session of the fixture bot attached to its workspace `workspace`.
async fn bound_session(f:&Fixture,workspace:Uuid)->Uuid {
    let session=f.session().await;
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1")
        .bind(session).bind(serde_json::to_value(Policy::requested()).unwrap())
        .execute(&f.pool).await.unwrap();
    f.bind_workspace(session,workspace).await;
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
async fn completed(runtime:&RunRuntime,id:&str,name:&str,arguments:Value)->ToolResult {
    let call=ToolCall{id:id.into(),name:name.into(),arguments};
    match runtime.tool(&call,&CancellationToken::new()).await.unwrap() {
        ToolAction::Completed(result)=>result,
        ToolAction::AwaitingInput(reason)=>panic!("{name} unexpectedly paused: {reason}"),
    }
}
#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn publication_always_requests_exact_approval_and_denial_leaves_no_transition() {
    let f=Fixture::new().await;let workspace=Uuid::new_v4();let session=bound_session(&f,workspace).await;
    let(runtime,run)=runtime(&f,session).await;let call=publication_call(&"a".repeat(64));
    let mut message=Message::text("assistant","");message.tool_calls.push(call.clone());runtime.save_message(&message).await.unwrap();
    assert!(matches!(runtime.tool(&call,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let pending=sqlx::query("SELECT tool_call,binding FROM approvals WHERE run_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(pending.get::<Value,_>("tool_call")["arguments"],call.arguments);
    let binding:Value=pending.get("binding");assert_eq!(binding["workspace_id"],json!(workspace));
    assert_eq!(binding["target"],json!({"repo":null,"dir":"app","branch":null}));
    assert_eq!(binding["owned_publication_branch"],format!("starkbot/{session}"));
    for removed in ["repo","branch","source_dir"] { assert!(binding.get(removed).is_none(),"{removed}"); }
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM session_publications WHERE workspace_id=$1")
        .bind(workspace).fetch_one(&f.pool).await.unwrap();assert_eq!(count,0,"approval must precede source preparation");
    approve(&f,run,false).await;
    match runtime.tool(&call,&CancellationToken::new()).await.unwrap() {
        ToolAction::Completed(result)=>assert!(result.is_error),_=>panic!("denial must complete without remote effects")
    }
    let binding=runtime.binding().await.unwrap();assert_eq!(binding.workspace_id,Some(workspace));
    let app=binding.checkouts.iter().find(|c| c.dir=="app").unwrap();
    assert_eq!((app.repo.as_deref(),app.lease_session_id),(None,None),"denial takes no lease and publishes nothing");
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM session_publications").fetch_one(&f.pool).await.unwrap();assert_eq!(count,0);
    let mut tx=runtime.fence.transaction().await.unwrap();assert!(!store::has_unresolved(&mut tx,session,None,None).await.unwrap());tx.commit().await.unwrap();
    f.cleanup().await;
}

/// Regression for the one-repo model: session A publishes the bot workspace's app
/// checkout in place while session B keeps its own leased, dirty checkout untouched.
#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn publishing_the_shared_app_checkout_records_its_remote_without_touching_other_sessions() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;let workspace=fake.workspace;
    let project=Policy{allow_write:true,allow_shell:true,..Policy::default()};
    sqlx::query("INSERT INTO project_settings(project_id,policy) VALUES($1,$2) ON CONFLICT(project_id) DO UPDATE SET policy=EXCLUDED.policy")
        .bind(f.project_id).bind(serde_json::to_value(project).unwrap()).execute(&f.pool).await.unwrap();
    f.controller_origin(&fake.url).await;
    let client=starkbot_buildr::BuildrClient::new(&fake.url,"fixture-key").unwrap();
    f.state.buildr=Some(client.clone());f.state.executor=Some(starkbot_buildr::ToolExecutor::new(client));
    let (a,b)=(bound_session(&f,workspace).await,bound_session(&f,workspace).await);
    let (branch_a,branch_b)=(format!("starkbot/{a}"),format!("starkbot/{b}"));

    // B clones a repository, commits on its own branch and leaves uncommitted work.
    let(runtime_b,run)=runtime(&f,b).await;
    assert!(!completed(&runtime_b,"clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})).await.is_error);
    assert!(!completed(&runtime_b,"write","write",json!({"repo":"reclipr","path":"B.md","content":"B\n"})).await.is_error);
    assert!(!completed(&runtime_b,"commit","git",json!({"op":"commit","message":"B notes","repo":"reclipr"})).await.is_error);
    assert!(!completed(&runtime_b,"dirty","write",json!({"repo":"reclipr","path":"WIP.md","content":"wip\n"})).await.is_error);
    finish(&f,run).await;
    let b_checkout=|f:&Fixture| {
        let pool=f.pool.clone();
        async move {
            let row:(Option<String>,Option<String>,Option<Uuid>,Uuid)=sqlx::query_as("SELECT repo,default_branch,lease_session_id,created_by_session FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'")
                .bind(workspace).fetch_one(&pool).await.unwrap();
            let branches:Vec<(Uuid,String)>=sqlx::query_as("SELECT session_id,branch FROM checkout_branches WHERE workspace_id=$1 AND dir='reclipr' ORDER BY session_id")
                .bind(workspace).fetch_all(&pool).await.unwrap();
            (row,branches)
        }
    };
    let b_before=b_checkout(&f).await;
    assert_eq!(b_before.0.2,Some(b));assert_eq!(b_before.1,vec![(b,branch_b.clone())]);
    let tree=|| (fake.git("reclipr",&["status","--porcelain"]),fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),fake.git("reclipr",&["rev-parse","HEAD"]));
    let tree_before=tree();
    assert_eq!((tree_before.0.as_str(),tree_before.1.as_str()),("?? WIP.md",branch_b.as_str()));

    // A develops in the unpublished app checkout (taking its lease) and snapshots it.
    let(runtime_a,run)=runtime(&f,a).await;
    assert!(!completed(&runtime_a,"index","write",json!({"repo":"app","path":"index.html","content":"<h1>App</h1>\n"})).await.is_error);
    let app_lease=|f:&Fixture| {
        let pool=f.pool.clone();
        async move { sqlx::query_scalar::<_,Option<Uuid>>("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='app'").bind(workspace).fetch_one(&pool).await.unwrap() }
    };
    assert_eq!(app_lease(&f).await,Some(a));
    let snapshot=completed(&runtime_a,"snapshot","publication_snapshot",json!({"repo":"app"})).await;
    assert!(!snapshot.is_error,"{:?}",snapshot.content);
    let digest=snapshot.content["snapshot"].as_str().unwrap().to_owned();
    finish(&f,run).await;

    // A's unpublished edits in app have no git state to prove clean: B never takes its
    // lease, neither now nor while A's publication of app is unfinished.
    let(runtime_b,run)=runtime(&f,b).await;
    let refused=completed(&runtime_b,"take-app","write",json!({"repo":"app","path":"B.html","content":"B\n"})).await;
    let error=refused.content["error"].as_str().unwrap_or_default().to_owned();
    assert!(refused.is_error&&error.contains(&a.to_string())&&error.contains("releases the workspace"),"{:?}",refused.content);
    finish(&f,run).await;
    let operation=Uuid::new_v4();
    sqlx::query("INSERT INTO session_publications(project_id,session_id,workspace_id,operation_id,integration_id,integration_version,state) VALUES($1,$2,$3,$4,$5,1,$6)")
        .bind(f.project_id).bind(a).bind(workspace).bind(operation).bind(f.buildr_id)
        .bind(json!({"phase":"publication","stage":"preparing","operation_id":operation,"workspace_id":workspace,"dir":"app","branch":branch_a,"arguments":publication_call(&digest).arguments}))
        .execute(&f.pool).await.unwrap();
    let(runtime_b,run)=runtime(&f,b).await;
    let refused=completed(&runtime_b,"take-app-publishing","write",json!({"repo":"app","path":"B.html","content":"B\n"})).await;
    assert!(refused.is_error&&refused.content["error"].as_str().unwrap().contains(&a.to_string()),"{:?}",refused.content);
    assert!(!fake.dir("app").join("B.html").exists());
    assert_eq!(app_lease(&f).await,Some(a));
    finish(&f,run).await;
    sqlx::query("DELETE FROM session_publications WHERE workspace_id=$1").bind(workspace).execute(&f.pool).await.unwrap();

    // A publishes: exact approval bound to the app checkout and A's owned branch.
    let project_before:Value=sqlx::query_scalar("SELECT to_jsonb(p) FROM projects p WHERE id=$1").bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    let(runtime_a,run)=runtime(&f,a).await;let call=publication_call(&digest);
    let mut message=Message::text("assistant","");message.tool_calls.push(call.clone());runtime_a.save_message(&message).await.unwrap();
    let before=sqlx::query("SELECT provider,model,context FROM sessions WHERE id=$1").bind(a).fetch_one(&f.pool).await.unwrap();
    assert!(matches!(runtime_a.tool(&call,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let binding:Value=sqlx::query_scalar("SELECT binding FROM approvals WHERE run_id=$1 AND call_id=$2").bind(run).bind(&call.id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(binding["target"],json!({"repo":null,"dir":"app","branch":null}));
    assert_eq!(binding["owned_publication_branch"],branch_a);assert_eq!(binding["workspace_id"],json!(workspace));
    let journals:i64=sqlx::query_scalar("SELECT count(*) FROM session_publications").fetch_one(&f.pool).await.unwrap();
    assert_eq!(journals,0,"approval precedes the journal");
    assert!(fake.state.lock().unwrap().publications.is_empty());
    approve(&f,run,true).await;
    let published=match runtime_a.tool(&call,&CancellationToken::new()).await.unwrap() {
        ToolAction::Completed(result)=>{assert!(!result.is_error,"{:?}",result.content);result.content}
        _=>panic!("approved publication should complete"),
    };
    assert_eq!(published["repo_full_name"],"octo-owner/published-app");
    assert_eq!(fake.state.lock().unwrap().pushed,vec![("app".to_owned(),branch_a.clone())]);

    // The app checkout now has its remote, A's branch as default; A keeps the lease.
    let app=sqlx::query("SELECT repo,default_branch,lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='app'").bind(workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(app.get::<Option<String>,_>("repo").as_deref(),Some("octo-owner/published-app"));
    assert_eq!(app.get::<Option<String>,_>("default_branch"),Some(branch_a.clone()));
    assert_eq!(app.get::<Option<Uuid>,_>("lease_session_id"),Some(a));
    let branches:Vec<(Uuid,String)>=sqlx::query_as("SELECT session_id,branch FROM checkout_branches WHERE workspace_id=$1 AND dir='app'").bind(workspace).fetch_all(&f.pool).await.unwrap();
    assert_eq!(branches,vec![(a,branch_a.clone())]);
    let journal=sqlx::query("SELECT session_id,state FROM session_publications WHERE workspace_id=$1").bind(workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(journal.get::<Uuid,_>("session_id"),a);
    let state:Value=journal.get("state");assert_eq!((&state["stage"],&state["dir"]),(&json!("succeeded"),&json!("app")));
    let event:Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_published'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!((&event["dir"],&event["repo"],&event["branch"]),(&json!("app"),&json!("octo-owner/published-app"),&json!(branch_a)));
    assert_eq!(fake.git("app",&["symbolic-ref","--short","HEAD"]),branch_a);
    let fresh=runtime_a.binding().await.unwrap();
    let checkout=fresh.checkouts.iter().find(|c| c.dir=="app").unwrap();
    assert_eq!((checkout.repo.as_deref(),checkout.branch.as_deref()),(Some("octo-owner/published-app"),Some(branch_a.as_str())));
    // B's checkout, lease, branch and working tree are untouched; session and bot defaults too.
    assert_eq!(b_checkout(&f).await,b_before);
    assert_eq!(tree(),tree_before);
    let after=sqlx::query("SELECT provider,model,context FROM sessions WHERE id=$1").bind(a).fetch_one(&f.pool).await.unwrap();
    for column in ["provider","model"]{assert_eq!(before.get::<Option<String>,_>(column),after.get::<Option<String>,_>(column));}
    assert_eq!(before.get::<Option<Value>,_>("context"),after.get::<Option<Value>,_>("context"));
    let project_after:Value=sqlx::query_scalar("SELECT to_jsonb(p) FROM projects p WHERE id=$1").bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(project_before,project_after);
    finish(&f,run).await;

    // After success, B takes the clean published tree's lease (from A's branch).
    let(runtime_b,run)=runtime(&f,b).await;
    let wrote=completed(&runtime_b,"edit-app","write",json!({"repo":"app","path":"B.html","content":"B\n"})).await;
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(app_lease(&f).await,Some(b));
    let acquired:Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_acquired'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!((&acquired["dir"],&acquired["previous_session_id"]),(&json!("app"),&json!(a)));
    finish(&f,run).await;
    // A verified publication never fences the publisher's next turn.
    let(status,next)=f.request("POST",&format!("/sessions/{a}/messages"),Some(&f.key),
        Some(json!({"message":"Continue editing the published app"}))).await;
    assert_eq!(status,StatusCode::ACCEPTED,"{next}");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn cancelled_publication_retains_recoverable_transition_without_poisoning_new_turns() {
    let f=Fixture::new().await;let workspace=Uuid::new_v4();let session=bound_session(&f,workspace).await;
    let requested = Policy { allow_provision:false, ..Policy::requested() };
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1")
        .bind(session).bind(serde_json::to_value(requested).unwrap())
        .execute(&f.pool).await.unwrap();
    let(runtime,run)=runtime(&f,session).await;let call=publication_call(&"a".repeat(64));
    let mut message=Message::text("assistant","");message.tool_calls.push(call.clone());runtime.save_message(&message).await.unwrap();
    assert!(matches!(runtime.tool(&call,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let operation=Uuid::new_v4();
    let state=json!({"phase":"publication","stage":"preparing","operation_id":operation,"workspace_id":workspace,
        "dir":"app","branch":format!("starkbot/{session}"),"arguments":call.arguments});
    sqlx::query("INSERT INTO session_publications(project_id,session_id,workspace_id,operation_id,integration_id,integration_version,state) VALUES($1,$2,$3,$4,$5,1,$6)")
        .bind(f.project_id).bind(session).bind(workspace).bind(operation).bind(f.buildr_id).bind(&state).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE tool_invocations SET state='started',checkpoint=$3 WHERE run_id=$1 AND call_id=$2")
        .bind(run).bind(&call.id).bind(state).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE runs SET status='cancelled' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    store::repair_terminal_tools(&mut tx,session).await.unwrap();
    assert!(!store::has_unresolved(&mut tx,session,None,None).await.unwrap(),"durable publication recovery must not require blindly replaying an orphaned mutation");
    tx.commit().await.unwrap();
    let transition:Value=sqlx::query_scalar("SELECT state FROM session_publications WHERE workspace_id=$1").bind(workspace).fetch_one(&f.pool).await.unwrap();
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
