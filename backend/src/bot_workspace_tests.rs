//! Phase 2 of REPO_MODEL_PLAN.md: a bot's Agent Chat sessions share one persistent
//! Buildr workspace and its checkouts (real PostgreSQL, stub Buildr simulator).
use super::test_support::{Fixture,ScratchDatabase};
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
/// The fixture project as a bot's agent context (Agent Chat: no repository) with two
/// unbound sessions.
async fn bot_sessions(f:&mut Fixture,fake:&FakeBuildr)->(Uuid,Uuid) {
    let (a,b)=(f.session().await,f.session().await);
    let bot=Uuid::new_v4();
    sqlx::query("INSERT INTO bots(id,name,color,created_by) VALUES($1,'Release bot','#7c9cff',$2)")
        .bind(bot).bind(f.actor.user_id).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE projects SET source_kind='empty',repo=NULL,bot_id=$2,is_agent_context=true WHERE id=$1")
        .bind(f.project_id).bind(bot).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE sessions SET repo='',branch=NULL,policy=$2 WHERE project_id=$1")
        .bind(f.project_id).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    connect(f,fake).await;
    (a,b)
}
async fn lease(f:&Fixture,workspace:Uuid)->Option<Uuid> {
    sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'")
        .bind(workspace).fetch_one(&f.pool).await.unwrap()
}
async fn binding(f:&Fixture,session:Uuid)->(Option<Uuid>,bool) {
    let row=sqlx::query("SELECT workspace_id,bot_workspace FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    (row.get("workspace_id"),row.get("bot_workspace"))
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
    assert_eq!(binding(&f,a).await,(Some(workspace),true));
    let cloned=completed(&runtime,"clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})).await;
    assert!(!cloned.is_error,"{:?}",cloned.content);
    let wrote=completed(&runtime,"write","write",json!({"repo":"reclipr","path":"NOTES.md","content":"A notes\n"})).await;
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(lease(&f,workspace).await,Some(a));
    finish(&f,run).await;

    // B attaches with no Buildr create call; the exact-action binding names the workspace.
    let (runtime,run)=start(&f,b).await;
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    let context=store::tool_context(&mut tx,b,run).await.unwrap();
    assert!(context.bot_session);assert_eq!(context.bot_workspace,Some(workspace));
    let call=ToolCall{id:"attach".into(),name:"workspace_create".into(),arguments:json!({})};
    let approval=store::approval_binding(&mut tx,run,&context,&call).await.unwrap();
    assert_eq!(approval["target"],json!({"bot_workspace":workspace}));
    tx.commit().await.unwrap();
    let attached=completed(&runtime,"attach","workspace_create",json!({})).await;
    assert!(!attached.is_error,"{:?}",attached.content);
    assert_eq!(attached.content["attached"],true);
    assert_eq!(attached.content["checkouts"],json!([{"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":null,"default_branch":"main","lease_session_id":a}]));
    assert_eq!(fake.requests_to("POST","/api/v1/workspaces").len(),1,"attaching provisions nothing");
    assert_eq!(binding(&f,b).await,(Some(workspace),true));
    // B reads A's checkout as it is, uncommitted work included, without taking the lease.
    let read=completed(&runtime,"read","read",json!({"repo":"ethereumdegen/reclipr","path":"NOTES.md"})).await;
    assert_eq!(read.content["content"],"A notes\n","{:?}",read.content);
    // B cannot mutate while A holds a dirty lease; the refusal names A.
    let refused=completed(&runtime,"write","write",json!({"repo":"reclipr","path":"B.md","content":"B\n"})).await;
    assert!(refused.is_error&&refused.content["error"].as_str().unwrap().contains(&a.to_string()),"{:?}",refused.content);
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

    // Now B takes the lease; the tree leaves A's branch for the default branch, and B's
    // first commit puts it on B's own branch.
    let (runtime,run)=start(&f,b).await;
    let wrote=completed(&runtime,"write","write",json!({"repo":"reclipr","path":"B.md","content":"B\n"})).await;
    assert!(!wrote.is_error,"{:?}",wrote.content);
    assert_eq!(lease(&f,workspace).await,Some(b));
    assert_eq!(fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),"main");
    let acquired:Value=sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_acquired'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(acquired["previous_session_id"],json!(a));
    let committed=completed(&runtime,"commit","git",json!({"op":"commit","message":"B notes","repo":"reclipr"})).await;
    assert!(!committed.is_error,"{:?}",committed.content);
    assert_eq!(fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),branch_b);
    assert_eq!(fake.git("reclipr",&["log","-1","--format=%s",&branch_a]),"A notes");
    assert_eq!(fake.git("reclipr",&["log","-2","--format=%s",&branch_b]),"B notes\nAdd clip trimming","branches stay per session");
    let branches:Vec<(Uuid,String)>=sqlx::query_as("SELECT session_id,branch FROM checkout_branches WHERE workspace_id=$1 ORDER BY created_at").bind(workspace).fetch_all(&f.pool).await.unwrap();
    assert_eq!(branches,vec![(a,branch_a.clone()),(b,branch_b.clone())]);
    finish(&f,run).await;

    // The bot page shows the workspace, its checkout and the lease holder.
    let(status,page)=f.request("GET","/bot-workspace",Some(&f.read_key),None).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{page}");
    assert_eq!(page["workspace_id"],json!(workspace));assert_eq!(page["status"],"ready");assert_eq!(page["current_connection"],true);
    assert_eq!(page["checkouts"][0]["lease_session_id"],json!(b));
    assert_eq!(page["checkouts"][0]["branches"],json!([branch_a,branch_b]));
    assert_eq!(page["sessions"].as_array().unwrap().len(),2);

    // Releasing keeps the bot workspace and its checkouts. A holds no lease; B left its
    // tree dirty, so B keeps the lease until it returns and the tree is clean.
    let(status,body)=f.request("POST",&format!("/sessions/{a}/release-workspace"),Some(&f.key),Some(json!({}))).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{body}");
    std::fs::write(fake.dir("reclipr").join("scratch.txt"),"wip\n").unwrap();
    let(status,body)=f.request("POST",&format!("/sessions/{b}/release-workspace"),Some(&f.key),Some(json!({}))).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{body}");
    assert_eq!((binding(&f,a).await,binding(&f,b).await),((None,false),(None,false)));
    assert_eq!(lease(&f,workspace).await,Some(b),"a dirty tree keeps its lease");
    let audit:Value=sqlx::query_scalar("SELECT data FROM audit_log WHERE action='workspace_released' AND resource_id=$1").bind(b).fetch_one(&f.pool).await.unwrap();
    assert_eq!(audit["leases_kept"],json!(["reclipr"]));
    let kept:(i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM bot_workspaces WHERE workspace_id=$1),(SELECT count(*) FROM workspace_checkouts WHERE workspace_id=$1)")
        .bind(workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(kept,(1,1),"release never deletes the bot workspace or its checkouts");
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

    // Other bots and projects never see or bind the workspace.
    let other=f.project().await;
    sqlx::query("UPDATE projects SET is_agent_context=true WHERE id=$1").bind(other).execute(&f.pool).await.unwrap();
    let mut tx=store::tenant_tx(&f.runtime,other).await.unwrap();
    for table in ["bot_workspaces","workspace_checkouts","checkout_branches"] {
        let visible:i64=sqlx::query_scalar(&format!("SELECT count(*) FROM {table}")).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(visible,0,"another bot cannot see {table}");
    }
    drop(tx);
    let stranger=Uuid::new_v4();
    sqlx::query("INSERT INTO sessions(id,project_id,repo,policy) VALUES($1,$2,'',$3)")
        .bind(stranger).bind(other).bind(serde_json::to_value(Policy::default()).unwrap()).execute(&f.pool).await.unwrap();
    for shared in [true,false] {
        assert!(sqlx::query("UPDATE sessions SET workspace_id=$2,bot_workspace=$3 WHERE id=$1").bind(stranger).bind(workspace).bind(shared)
            .execute(&f.pool).await.is_err(),"another project's session cannot bind the bot workspace (shared={shared})");
    }
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn legacy_repository_project_sessions_keep_dedicated_workspaces() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    // A legacy repository project is its own bot's agent context, with a repository.
    sqlx::query("UPDATE projects SET is_agent_context=true WHERE id=$1").bind(f.project_id).execute(&f.pool).await.unwrap();
    let session=f.session().await;
    sqlx::query("UPDATE sessions SET policy=$2 WHERE id=$1").bind(session).bind(serde_json::to_value(Policy::requested()).unwrap()).execute(&f.pool).await.unwrap();
    connect(&mut f,&fake).await;
    let (runtime,run)=start(&f,session).await;
    let context=runtime.binding().await.unwrap();
    assert!(!context.bot_session&&context.bot_workspace.is_none());
    let call=ToolCall{id:"create".into(),name:"workspace_create".into(),arguments:json!({})};
    assert_eq!(starkbot_buildr::approval_target(&call,&context),Value::Null,"legacy approval digests are unchanged");
    let created=completed(&runtime,"create","workspace_create",json!({})).await;
    assert!(!created.is_error,"{:?}",created.content);
    assert_eq!(fake.requests_to("POST","/api/v1/workspaces"),vec![json!({"name":null,"repo_full_name":"test/app"})]);
    assert_eq!(binding(&f,session).await,(Some(fake.workspace),false));
    let bots:i64=sqlx::query_scalar("SELECT count(*) FROM bot_workspaces").fetch_one(&f.pool).await.unwrap();
    assert_eq!(bots,0,"legacy sessions never create a bot workspace");
    // A second session asking for a workspace provisions its own, never attaches.
    let second=f.session().await;
    finish(&f,run).await;
    let (runtime,_)=start(&f,second).await;
    assert!(runtime.binding().await.unwrap().bot_workspace.is_none());
    // Dedicated bindings stay unique.
    assert!(sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1").bind(second).bind(fake.workspace)
        .execute(&f.pool).await.is_err(),"a dedicated workspace binds exactly one session");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn scheduler_admits_one_running_run_per_shared_workspace() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,b)=bot_sessions(&mut f,&fake).await;
    let workspace=fake.workspace;
    sqlx::query("INSERT INTO bot_workspaces(project_id,workspace_id,integration_id,integration_version,created_by_session) VALUES($1,$2,$3,1,$4)")
        .bind(f.project_id).bind(workspace).bind(f.buildr_id).bind(a).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE sessions SET workspace_id=$2,bot_workspace=true WHERE project_id=$1")
        .bind(f.project_id).bind(workspace).execute(&f.pool).await.unwrap();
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
async fn migration_0007_moves_session_checkouts_forward() {
    let scratch=ScratchDatabase::new().await;let pool=&scratch.pool;
    // Apply the schema as of phase 1 (0001..0006) from a copy of those migration files.
    let phase1=std::env::temp_dir().join(format!("starkbot-migrations-{}",Uuid::new_v4().simple()));
    std::fs::create_dir_all(&phase1).unwrap();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"),"/migrations")).unwrap() {
        let path=entry.unwrap().path();
        if path.file_name().unwrap().to_str().unwrap()<"0007" {
            std::fs::copy(&path,phase1.join(path.file_name().unwrap())).unwrap();
        }
    }
    sqlx::migrate::Migrator::new(phase1.as_path()).await.unwrap().run(pool).await.unwrap();
    std::fs::remove_dir_all(&phase1).unwrap();
    let (project,session,workspace)=(Uuid::new_v4(),Uuid::new_v4(),Uuid::new_v4());
    sqlx::query("INSERT INTO projects(id,name) VALUES($1,'Agent')").bind(project).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO sessions(id,project_id,repo,policy,workspace_id) VALUES($1,$2,'',$3,$4)")
        .bind(session).bind(project).bind(serde_json::to_value(Policy::default()).unwrap()).bind(workspace).execute(pool).await.unwrap();
    for (repo,dir,branch) in [("ethereumdegen/reclipr","reclipr",Some(format!("starkbot/{session}"))),("acme/api","api",None)] {
        sqlx::query("INSERT INTO session_checkouts(project_id,session_id,workspace_id,repo,dir,branch,run_id,call_id) VALUES($1,$2,$3,$4,$5,$6,$7,'clone')")
            .bind(project).bind(session).bind(workspace).bind(repo).bind(dir).bind(branch).bind(Uuid::new_v4()).execute(pool).await.unwrap();
    }
    crate::MIGRATOR.run(pool).await.unwrap();
    let moved:Vec<(String,Uuid,Option<Uuid>,Option<String>)>=sqlx::query_as("SELECT repo,created_by_session,lease_session_id,default_branch FROM workspace_checkouts WHERE workspace_id=$1 ORDER BY dir")
        .bind(workspace).fetch_all(pool).await.unwrap();
    assert_eq!(moved,vec![("acme/api".into(),session,Some(session),None),("ethereumdegen/reclipr".into(),session,Some(session),None)],
        "rows keep their dirs, and the cloning session keeps its possibly dirty tree's lease");
    let dirs:Vec<String>=sqlx::query_scalar("SELECT dir FROM workspace_checkouts ORDER BY dir").fetch_all(pool).await.unwrap();
    assert_eq!(dirs,["api","reclipr"]);
    let branches:Vec<(Uuid,String,String)>=sqlx::query_as("SELECT session_id,dir,branch FROM checkout_branches").fetch_all(pool).await.unwrap();
    assert_eq!(branches,vec![(session,"reclipr".into(),format!("starkbot/{session}"))]);
    let dropped:Option<String>=sqlx::query_scalar("SELECT to_regclass('public.session_checkouts')::text").fetch_one(pool).await.unwrap();
    assert_eq!(dropped,None);
    let shared:bool=sqlx::query_scalar("SELECT bot_workspace FROM sessions WHERE id=$1").bind(session).fetch_one(pool).await.unwrap();
    assert!(!shared,"existing bindings stay dedicated");
    scratch.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn shared_bindings_stay_shared_and_runs_of_other_connections_never_use_them() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let (a,b)=bot_sessions(&mut f,&fake).await;
    let (old,new)=(fake.workspace,Uuid::new_v4());
    sqlx::query("INSERT INTO bot_workspaces(project_id,workspace_id,integration_id,integration_version,created_by_session) VALUES($1,$2,$3,1,$4)")
        .bind(f.project_id).bind(old).bind(f.buildr_id).bind(a).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE sessions SET workspace_id=$2,bot_workspace=true WHERE id=$1").bind(a).bind(old).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session,run_id,call_id,lease_session_id) VALUES($1,$2,'ethereumdegen/reclipr','reclipr',$3,$4,'clone',$3)")
        .bind(f.project_id).bind(old).bind(a).bind(Uuid::new_v4()).execute(&f.pool).await.unwrap();

    // A shared session never gets a session repository (publication would bind the
    // shared app directory to it).
    assert!(sqlx::query("UPDATE sessions SET repo='ethereumdegen/app',branch=$2 WHERE id=$1").bind(a).bind(format!("starkbot/{a}"))
        .execute(&f.pool).await.is_err(),"a shared session cannot take a repository");

    // Runs pinned to the creating connection use the workspace; after the connection is
    // replaced, runs see no binding (tools refuse, workspace_create re-attaches/creates).
    let current=Uuid::new_v4();f.running_run(a,current,1).await;
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    let context=store::tool_context(&mut tx,a,current).await.unwrap();
    assert_eq!((context.workspace_id,context.checkouts.len()),(Some(old),1));
    tx.commit().await.unwrap();
    finish(&f,current).await;
    sqlx::query("UPDATE project_integrations SET version=2 WHERE id=$1").bind(f.buildr_id).execute(&f.pool).await.unwrap();
    let replaced=Uuid::new_v4();f.running_run(a,replaced,1).await;
    sqlx::query("UPDATE runs SET integration_version=2 WHERE id=$1").bind(replaced).execute(&f.pool).await.unwrap();
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    let context=store::tool_context(&mut tx,a,replaced).await.unwrap();
    assert_eq!((context.workspace_id,context.bot_workspace,context.checkouts.len()),(None,None,0),"a stale shared workspace is never used");
    assert!(context.shared_workspace);
    let view=store::tool_context(&mut tx,a,Uuid::nil()).await.unwrap();
    assert_eq!(view.workspace_id,Some(old),"read-only views still show the binding");
    tx.commit().await.unwrap();
    finish(&f,replaced).await;

    // The replacement keeps a tombstone: neither the old nor the new bot workspace can
    // become a dedicated binding, even while sessions still share the old one.
    sqlx::query("UPDATE bot_workspaces SET workspace_id=$2,integration_version=2 WHERE project_id=$1").bind(f.project_id).bind(new).execute(&f.pool).await.unwrap();
    for workspace in [old,new] {
        assert!(sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1").bind(b).bind(workspace)
            .execute(&f.pool).await.is_err(),"{workspace} cannot be bound as a dedicated workspace");
        assert!(sqlx::query("INSERT INTO sessions(id,project_id,repo,policy,workspace_id) VALUES($1,$2,'',$3,$4)")
            .bind(Uuid::new_v4()).bind(f.project_id).bind(serde_json::to_value(Policy::default()).unwrap()).bind(workspace)
            .execute(&f.pool).await.is_err(),"a new session cannot claim {workspace}");
    }
    let leased:Option<Uuid>=sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1").bind(old).fetch_one(&f.pool).await.unwrap();
    assert_eq!(leased,Some(a),"the shared checkout and its lease are untouched");
    drop(fake);f.cleanup().await;
}
