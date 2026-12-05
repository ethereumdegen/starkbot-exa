//! Getting a session unstuck after an uncertain remote operation: an uncertain
//! `pull_request` is re-issued once (in the run, and by reconciliation) and settles; a
//! member resolves an unresolved operation by hand; the bot's owner or an admin
//! force-releases a stuck session's checkout lease; and a holder paused on unresolved
//! operations is listed `unreconciled`. Real PostgreSQL and the loopback Buildr simulator.
use super::test_support::{Actor, Fixture};
use crate::{runtime::RunRuntime, store::{self,Fence}};
use axum::http::StatusCode;
use serde_json::{Value,json};
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::{FakeBuildr,PullRequestFault};
use starkbot_core::{Message,Policy,ToolCall,ToolResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// A runtime for a new running run of `session`, holding the scheduler lease (`fence`).
async fn runtime_for(f:&Fixture,session:Uuid,run:Uuid,fence:i64)->RunRuntime {
    let holder=Uuid::new_v4();
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=$3,run_id=$2,expires_at=now()+interval '5 minutes'")
        .bind(holder).bind(run).bind(fence).execute(&f.pool).await.unwrap();
    let row=sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    RunRuntime::new(f.state.clone(),store::session(&row).unwrap(),Fence{pool:f.runtime.clone(),project_id:f.project_id,run_id:run,holder,token:fence})
}
async fn runtime(f:&Fixture,session:Uuid)->(RunRuntime,Uuid) {
    let run=Uuid::new_v4();
    f.running_run(session,run,1).await;
    (runtime_for(f,session,run,1).await,run)
}
/// A session attached to the bot's simulated workspace; write, shell and publish are granted.
async fn bound_session(f:&mut Fixture,fake:&FakeBuildr)->Uuid {
    let session=f.session().await;
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1")
        .bind(session).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    f.bind_workspace(session,fake.workspace).await;
    let project=Policy{allow_write:true,allow_shell:true,allow_publish:true,..Policy::default()};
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
/// A session that cloned `ethereumdegen/reclipr`, committed to its branch and pushed it.
async fn pushed(f:&mut Fixture,fake:&FakeBuildr)->(Uuid,RunRuntime,Uuid) {
    let session=bound_session(f,fake).await;
    let (runtime,run)=runtime(f,session).await;
    for (id,name,arguments) in [
        ("clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})),
        ("lessons","write",json!({"repo":"reclipr","path":"LESSONS.md","content":"lesson 1\n"})),
        ("commit","git",json!({"op":"commit","message":"Add lessons","repo":"reclipr"})),
        ("push","git",json!({"op":"push","repo":"reclipr"})),
    ] {
        let result=completed(&runtime,id,name,arguments).await;
        assert!(!result.is_error,"{id}: {}",result.content);
    }
    (session,runtime,run)
}
fn open_pr()->Value {
    json!({"repo":"ethereumdegen/reclipr","title":"Add lessons","body":"Five new lessons"})
}
fn fault(fake:&FakeBuildr,fault:PullRequestFault) {
    fake.state.lock().unwrap().pull_request_faults.push(fault);
}
async fn invocation(f:&Fixture,run:Uuid,call:&str)->(String,Value) {
    sqlx::query_as("SELECT state,COALESCE(result,'null'::jsonb) FROM tool_invocations WHERE run_id=$1 AND call_id=$2").bind(run).bind(call).fetch_one(&f.pool).await.unwrap()
}
async fn unresolved(f:&Fixture,session:Uuid)->bool {
    let mut tx=f.pool.begin().await.unwrap();
    store::has_unresolved(&mut tx,session,None,None).await.unwrap()
}
async fn events(f:&Fixture,run:Uuid,kind:&str)->Vec<Value> {
    sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind=$2 ORDER BY id").bind(run).bind(kind).fetch_all(&f.pool).await.unwrap()
}
async fn run_status(f:&Fixture,run:Uuid)->String {
    sqlx::query_scalar("SELECT status FROM runs WHERE id=$1").bind(run).fetch_one(&f.pool).await.unwrap()
}
async fn lease(f:&Fixture,fake:&FakeBuildr,dir:&str)->Option<Uuid> {
    sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir=$2").bind(fake.workspace).bind(dir).fetch_one(&f.pool).await.unwrap()
}
fn listed<'a>(checkouts:&'a Value,dir:&str)->&'a Value {
    checkouts.as_array().unwrap().iter().find(|c| c["dir"]==dir).unwrap()
}
/// Session `holder` attached to the workspace, holding `dir`'s lease, whose run paused
/// (awaiting input) on an indeterminate `pull_request` (as App Platform's replaced 502
/// left the production run): its context ends with that unanswered call.
async fn paused_holder(f:&Fixture,fake:&FakeBuildr,dir:&str)->(Uuid,Uuid,ToolCall) {
    let holder=f.session().await;
    f.bind_workspace(holder,fake.workspace).await;
    let run=Uuid::new_v4();
    f.running_run(holder,run,1).await;
    sqlx::query("UPDATE runs SET status='awaiting_input',error='remote outcome is indeterminate: HTTP 502: App Platform replaced the response body; do not replay this mutation without reconciliation' WHERE id=$1")
        .bind(run).execute(&f.pool).await.unwrap();
    let call=ToolCall{id:"stuck-pr".into(),name:"pull_request".into(),arguments:open_pr()};
    let value=serde_json::to_value(&call).unwrap();
    sqlx::query("INSERT INTO tool_invocations(project_id,run_id,call_id,call,digest,permission,state,checkpoint,fence) VALUES($1,$2,$3,$4,$5,'publish','indeterminate',$6,1)")
        .bind(f.project_id).bind(run).bind(&call.id).bind(&value).bind(store::digest(&value).unwrap())
        .bind(json!({"tool_call_id":call.id,"workspace_id":fake.workspace,"kind":"pull_request","phase":"dispatching"}))
        .execute(&f.pool).await.unwrap();
    let mut assistant=Message::text("assistant","");
    assistant.tool_calls=vec![call.clone()];
    let context=vec![Message::text("user","open a PR"),assistant];
    for message in &context {
        sqlx::query("INSERT INTO messages(project_id,session_id,run_id,message) VALUES($1,$2,$3,$4)")
            .bind(f.project_id).bind(holder).bind(run).bind(serde_json::to_value(message).unwrap()).execute(&f.pool).await.unwrap();
    }
    sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1").bind(holder).bind(serde_json::to_value(context).unwrap()).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$3 WHERE workspace_id=$1 AND dir=$2")
        .bind(fake.workspace).bind(dir).bind(holder).execute(&f.pool).await.unwrap();
    (holder,run,call)
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn an_uncertain_pull_request_is_reissued_once_and_settles_in_the_run() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (session,runtime,run)=pushed(&mut f,&fake).await;
    // Buildr's 502 after GitHub opened it, replaced by App Platform: the re-issue
    // returns that open pull request instead of a duplicate.
    fault(&fake,PullRequestFault::Replaced{opened:true});
    let opened=completed(&runtime,"pr","pull_request",open_pr()).await;
    assert!(!opened.is_error,"{}",opened.content);
    assert_eq!((&opened.content["created"],&opened.content["html_url"]),(&json!(false),&json!("https://github.com/ethereumdegen/reclipr/pull/1")));
    assert!(opened.content["message"].as_str().unwrap().contains("re-issuing the same request returned the open pull request"),"{}",opened.content);
    let sent=fake.requests_to("POST","/pull-request");
    assert_eq!(sent.len(),2,"re-issued exactly once");
    assert_eq!(sent[0],sent[1],"the same request");
    // Omitted base: the checkout's recorded default branch, sent explicitly.
    assert_eq!(sent[0]["base"],"main");
    assert_eq!(fake.state.lock().unwrap().pull_requests.len(),1);
    assert_eq!(invocation(&f,run,"pr").await.0,"completed");
    assert!(!unresolved(&f,session).await,"nothing is left unresolved");
    assert!(events(&f,run,"error").await.is_empty(),"no indeterminate pause was recorded");

    // A definite refusal (422 with GitHub's reason) is a plain error result, never re-issued.
    fault(&fake,PullRequestFault::Refused{status:422,message:"Validation Failed: base branch nope does not exist".into()});
    let refused=completed(&runtime,"refused","pull_request",json!({"repo":"reclipr","title":"Into nope","base":"nope"})).await;
    assert!(refused.is_error&&refused.content["status"]==422,"{}",refused.content);
    assert!(refused.content["error"].as_str().unwrap().contains("base branch nope does not exist"),"{}",refused.content);
    assert_eq!(refused.disposition,None);
    assert_eq!(fake.requests_to("POST","/pull-request").len(),3);
    assert_eq!(invocation(&f,run,"refused").await.0,"completed");
    assert!(!unresolved(&f,session).await);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_pull_request_uncertain_twice_pauses_and_reconcile_reissues_it_and_resumes_the_run() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (session,runtime,run)=pushed(&mut f,&fake).await;
    fault(&fake,PullRequestFault::Replaced{opened:false});
    fault(&fake,PullRequestFault::Replaced{opened:false});
    let ToolAction::AwaitingInput(reason)=tool(&runtime,"pr","pull_request",open_pr()).await else { panic!("both answers were uncertain") };
    assert!(reason.contains("re-issuing the same request was uncertain too"),"{reason}");
    assert_eq!(invocation(&f,run,"pr").await.0,"indeterminate");
    assert_eq!(fake.requests_to("POST","/pull-request").len(),2);
    assert!(unresolved(&f,session).await);
    // The agent loop pauses the run awaiting input with that reason.
    sqlx::query("UPDATE runs SET status='awaiting_input',error=$2 WHERE id=$1").bind(run).bind(&reason).execute(&f.pool).await.unwrap();
    let (status,listing)=f.request("GET",&format!("/sessions/{session}/unresolved"),Some(&f.read_key),None).await;
    assert_eq!(status,StatusCode::OK,"{listing}");
    assert_eq!((listing[0]["tool"].as_str(),listing[0]["tool_call_id"].as_str(),&listing[0]["arguments"]["title"]),(Some("pull_request"),Some("pr"),&json!("Add lessons")));

    // Reconcile re-issues the same request once; Buildr's answer settles the call and
    // the paused run resumes, like after an approval.
    let (status,body)=f.request("POST",&format!("/runs/{run}/reconcile"),Some(&f.key),None).await;
    assert_eq!(status,StatusCode::OK,"{body}");
    assert_eq!(body["status"],"queued","the settled run resumes");
    let (state,result)=invocation(&f,run,"pr").await;
    assert_eq!((state.as_str(),&result["content"]["created"],&result["content"]["reconciled"]),("completed",&json!(true),&json!(true)),"{result}");
    let sent=fake.requests_to("POST","/pull-request");
    assert_eq!(sent.len(),3);
    assert_eq!(sent[2],sent[0],"reconciliation re-issues exactly the same request");
    assert_eq!(fake.state.lock().unwrap().pull_requests.len(),1);
    let settled=events(&f,run,"pull_request_settled").await;
    assert_eq!((settled.len(),&settled[0]["by"]["by"]),(1,&json!("reconcile")));
    let audit:Value=sqlx::query_scalar("SELECT data FROM audit_log WHERE action='remote_jobs_reconciled' AND resource_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!((&audit["settled_call_ids"],&audit["remaining_uncertainty"],&audit["automatically_resumed"]),(&json!(["pr"]),&json!(false),&json!(true)));
    assert!(!unresolved(&f,session).await);
    // The resumed run gets the settled result for the waiting call, without dispatching.
    sqlx::query("UPDATE runs SET status='running',fence=2 WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let resumed=runtime_for(&f,session,run,2).await;
    let again=completed(&resumed,"pr","pull_request",open_pr()).await;
    assert_eq!(again.content["html_url"],"https://github.com/ethereumdegen/reclipr/pull/1");
    assert_eq!(fake.requests_to("POST","/pull-request").len(),3);
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_holder_paused_on_unresolved_operations_is_listed_unreconciled_and_named_in_refusals() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=bound_session(&mut f,&fake).await;
    let (runtime,_)=runtime(&f,session).await;
    assert!(!completed(&runtime,"clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})).await.is_error);
    let (holder,stuck,_)=paused_holder(&f,&fake,"reclipr").await;
    let expected=json!({"session_id":holder,"holder":"unreconciled","run_id":stuck});
    let (_,checkouts)=f.request("GET",&format!("/sessions/{session}/checkouts"),Some(&f.key),None).await;
    assert_eq!(listed(&checkouts,"reclipr")["lease"],expected,"awaiting input on unresolved operations is not active");
    let listing=completed(&runtime,"list","repo_list",json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"],"reclipr")["lease"],expected);
    let (status,workspace)=f.request("GET","/bot-workspace",Some(&f.key),None).await;
    assert_eq!(status,StatusCode::OK,"{workspace}");
    assert_eq!(listed(&workspace["checkouts"],"reclipr")["lease"],expected);
    // Refusals send the user to Starkbot's Resolve or Release lease, never to Buildr.
    let refused=completed(&runtime,"mine","write",json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    let message=refused.content["error"].as_str().unwrap();
    assert!(refused.is_error&&message.contains(&format!("in run {stuck}"))&&message.contains("use Resolve on its run")&&message.contains("Release lease")&&message.contains("not Buildr's"),"{message}");
    // A holder awaiting only an approval is active.
    let call:Value=sqlx::query_scalar("SELECT call FROM tool_invocations WHERE run_id=$1").bind(stuck).fetch_one(&f.pool).await.unwrap();
    sqlx::query("UPDATE tool_invocations SET state='prepared',checkpoint=NULL WHERE run_id=$1").bind(stuck).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO approvals(id,project_id,run_id,call_id,tool_call,digest,binding,status,expires_at) VALUES($1,$2,$3,'stuck-pr',$4,'d','{}','pending',now()+interval '30 minutes')")
        .bind(Uuid::new_v4()).bind(f.project_id).bind(stuck).bind(&call).execute(&f.pool).await.unwrap();
    let (_,checkouts)=f.request("GET",&format!("/sessions/{session}/checkouts"),Some(&f.key),None).await;
    assert_eq!(listed(&checkouts,"reclipr")["lease"],json!({"session_id":holder,"holder":"active"}));
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn a_member_resolves_an_unresolved_operation_and_the_paused_run_resumes() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let _=bound_session(&mut f,&fake).await;
    fake.seed_checkout("ethereumdegen/reclipr","reclipr");
    sqlx::query("INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,default_branch,created_by_session) SELECT $1,$2,'ethereumdegen/reclipr','reclipr','main',created_by_session FROM workspace_checkouts WHERE workspace_id=$2 AND dir='app'")
        .bind(f.project_id).bind(fake.workspace).execute(&f.pool).await.unwrap();
    let (holder,stuck,call)=paused_holder(&f,&fake,"reclipr").await;
    let viewer=f.actor(f.project_id,"viewer","read").await;
    let member=f.actor(f.project_id,"member","control").await;
    let resolve=|outcome:&str| json!({"tool_call_id":call.id,"outcome":outcome});
    // Only control authority resolves.
    for key in [&viewer.key,&f.read_key] {
        let (status,_)=f.request("POST",&format!("/runs/{stuck}/resolve"),Some(key),Some(resolve("not_applied"))).await;
        assert_eq!(status,StatusCode::FORBIDDEN);
    }
    let (status,listing)=f.request("GET",&format!("/sessions/{holder}/unresolved"),Some(&viewer.key),None).await;
    assert_eq!(status,StatusCode::OK,"{listing}");
    assert_eq!((listing.as_array().unwrap().len(),&listing[0]["run_id"],&listing[0]["run_status"]),(1,&json!(stuck),&json!("awaiting_input")));
    let (status,run)=f.request("POST",&format!("/runs/{stuck}/resolve"),Some(&member.key),Some(resolve("not_applied"))).await;
    assert_eq!(status,StatusCode::OK,"{run}");
    assert_eq!(run["status"],"queued","nothing else is unresolved, so the paused run resumes");
    let (state,result)=invocation(&f,stuck,&call.id).await;
    assert_eq!((state.as_str(),&result["is_error"],&result["disposition"],&result["content"]["outcome"]),("completed",&json!(true),&json!("remote_not_started"),&json!("not_applied")));
    assert!(result["content"]["error"].as_str().unwrap().contains("confirmed it did not happen"),"{result}");
    let resolved=events(&f,stuck,"operation_resolved").await;
    assert_eq!((&resolved[0]["user_id"],&resolved[0]["outcome"],&resolved[0]["tool"]),(&json!(member.user_id),&json!("not_applied"),&json!("pull_request")));
    assert!(!unresolved(&f,holder).await);
    assert_eq!(fake.requests_to("POST","/pull-request").len(),0,"resolving never dispatches");
    let (status,_)=f.request("POST",&format!("/runs/{stuck}/resolve"),Some(&member.key),Some(resolve("applied"))).await;
    assert_eq!(status,StatusCode::CONFLICT,"already settled");

    // `applied` on an ended run: success by attestation, the unknown result in the
    // session's context replaced, and the run stays ended.
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1").bind(stuck).execute(&f.pool).await.unwrap();
    let ended=Uuid::new_v4();
    f.running_run(holder,ended,1).await;
    sqlx::query("UPDATE runs SET status='cancelled',cancel_requested=true WHERE id=$1").bind(ended).execute(&f.pool).await.unwrap();
    let build=ToolCall{id:"stuck-build".into(),name:"build".into(),arguments:json!({"repo":"reclipr","cmd":"cargo build"})};
    let value=serde_json::to_value(&build).unwrap();
    let unknown=ToolResult{content:json!({"error":"The originating run ended (cancelled) before this tool result was recorded."}),is_error:true,remote_job_id:None,disposition:Some("interrupted_remote_unknown".into())};
    sqlx::query("INSERT INTO tool_invocations(project_id,run_id,call_id,call,digest,permission,state,result,checkpoint,fence) VALUES($1,$2,$3,$4,$5,'shell','indeterminate',$6,$7,1)")
        .bind(f.project_id).bind(ended).bind(&build.id).bind(&value).bind(store::digest(&value).unwrap()).bind(serde_json::to_value(&unknown).unwrap())
        .bind(json!({"tool_call_id":build.id,"workspace_id":fake.workspace,"job_id":Uuid::new_v4(),"kind":"build","phase":"polling"}))
        .execute(&f.pool).await.unwrap();
    let mut assistant=Message::text("assistant","");assistant.tool_calls=vec![build.clone()];
    let mut tool_message=Message::text("tool",serde_json::to_string(&unknown).unwrap());tool_message.tool_call_id=Some(build.id.clone());tool_message.is_error=true;
    sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1").bind(holder).bind(serde_json::to_value(vec![assistant,tool_message]).unwrap()).execute(&f.pool).await.unwrap();
    assert!(unresolved(&f,holder).await);
    let (status,run)=f.request("POST",&format!("/runs/{ended}/resolve"),Some(&f.key),Some(json!({"tool_call_id":build.id,"outcome":"applied"}))).await;
    assert_eq!(status,StatusCode::OK,"{run}");
    assert_eq!(run["status"],"cancelled","an ended run stays ended");
    let (_,result)=invocation(&f,ended,&build.id).await;
    assert_eq!((&result["is_error"],&result["disposition"],&result["content"]["outcome"]),(&json!(false),&json!("remote_finished"),&json!("applied")));
    let context:Value=sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(holder).fetch_one(&f.pool).await.unwrap();
    let replaced:ToolResult=serde_json::from_str(context[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(replaced.disposition.as_deref(),Some("remote_finished"),"the session's next run is not parked on it");
    assert!(!unresolved(&f,holder).await);
    drop(fake);f.cleanup().await;
}

async fn release(f:&Fixture,key:&str,dir:&str,holder:Uuid)->(StatusCode,Value) {
    f.request("POST","/bot-workspace/release-lease",Some(key),Some(json!({"dir":dir,"session_id":holder}))).await
}
async fn can_release(f:&Fixture,actor:&Actor)->Value {
    f.request("GET","/bot-workspace",Some(&actor.key),None).await.1["can_release_leases"].clone()
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn the_bots_owner_or_an_admin_force_releases_a_stuck_sessions_lease() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=bound_session(&mut f,&fake).await;
    let (runtime,_)=runtime(&f,session).await;
    assert!(!completed(&runtime,"clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})).await.is_error);
    let (holder,stuck,call)=paused_holder(&f,&fake,"reclipr").await;
    let member=f.actor(f.project_id,"member","control").await;
    let viewer=f.actor(f.project_id,"viewer","read").await;
    // A plain member (not the bot's owner) and a viewer are refused.
    for actor in [&member,&viewer] {
        assert_eq!(release(&f,&actor.key,"reclipr",holder).await.0,StatusCode::FORBIDDEN);
        assert_eq!(can_release(&f,actor).await,json!(false));
    }
    assert_eq!(can_release(&f,&f.actor).await,json!(true));
    // A stale view of the holder is refused.
    assert_eq!(release(&f,&f.key,"reclipr",Uuid::new_v4()).await.0,StatusCode::CONFLICT);
    assert_eq!(lease(&f,&fake,"reclipr").await,Some(holder));

    let (status,released)=release(&f,&f.key,"reclipr",holder).await;
    assert_eq!(status,StatusCode::OK,"{released}");
    assert_eq!((&released["previous_session_id"],&released["cancelled_run_ids"],&released["dirty"]),(&json!(holder),&json!([stuck]),&json!(false)));
    assert_eq!(released["abandoned"],json!([{"run_id":stuck,"tool_call_id":call.id,"tool":"pull_request"}]));
    assert!(released["message"].as_str().unwrap().contains("clean"),"{released}");
    assert_eq!(run_status(&f,stuck).await,"cancelled");
    assert_eq!(lease(&f,&fake,"reclipr").await,None);
    let (state,result)=invocation(&f,stuck,&call.id).await;
    assert_eq!((state.as_str(),&result["disposition"],&result["content"]["outcome"]),("completed",&json!("remote_unknown_settled"),&json!("abandoned")));
    let abandoned=events(&f,stuck,"operation_abandoned").await;
    assert_eq!((abandoned.len(),&abandoned[0]["user_id"]),(1,&json!(f.actor.user_id)));
    assert!(!unresolved(&f,holder).await);
    // The holder's context carries the abandoned result, not an unknown one.
    let context:Value=sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(holder).fetch_one(&f.pool).await.unwrap();
    let settled:ToolResult=serde_json::from_str(context.as_array().unwrap().last().unwrap()["text"].as_str().unwrap()).unwrap();
    assert_eq!(settled.disposition.as_deref(),Some("remote_unknown_settled"));
    assert_eq!(fake.requests_to("POST","/pull-request").len(),0);
    // Another session now takes the checkout.
    let mine=completed(&runtime,"mine","write",json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    assert!(!mine.is_error,"{}",mine.content);
    assert_eq!(lease(&f,&fake,"reclipr").await,Some(session));

    // The bot's owner may release even as a plain member.
    sqlx::query("UPDATE bots SET created_by=$2 WHERE id=$1").bind(f.project_id).bind(member.user_id).execute(&f.pool).await.unwrap();
    assert_eq!(can_release(&f,&member).await,json!(true));
    let (status,released)=release(&f,&member.key,"reclipr",session).await;
    assert_eq!(status,StatusCode::OK,"{released}");
    assert_eq!(released["dirty"],json!(true),"the new holder's uncommitted file stays");
    assert!(released["message"].as_str().unwrap().contains("orphaned checkout"),"{released}");
    assert!(fake.dir("reclipr").join("MINE.md").exists(),"files are never touched");
    assert_eq!(lease(&f,&fake,"reclipr").await,None);
    let audit:i64=sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='checkout_lease_released'").fetch_one(&f.pool).await.unwrap();
    assert_eq!(audit,2);
    drop(fake);f.cleanup().await;
}
