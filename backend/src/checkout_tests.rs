use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self,Fence}};
use serde_json::{Value,json};
use sqlx::Row;
use starkbot_agent::{Runtime,ToolAction};
use starkbot_buildr::testing::FakeBuildr;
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
/// Agent Chat shape: a session attached to the bot's simulated workspace. The project
/// grants write and shell, never publish, so pushes need exact approval.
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
async fn completed(runtime:&RunRuntime,id:&str,name:&str,arguments:Value)->ToolResult {
    let call=ToolCall{id:id.into(),name:name.into(),arguments};
    match runtime.tool(&call,&CancellationToken::new()).await.unwrap() {
        ToolAction::Completed(result)=>result,
        ToolAction::AwaitingInput(reason)=>panic!("{name} unexpectedly paused: {reason}"),
    }
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn agent_chat_clones_inspects_read_only_refuses_unknown_repos_and_branches_on_first_commit() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let other=f.session().await;
    let session=bound_session(&mut f,&fake).await;
    let(runtime,run)=runtime(&f,session).await;
    let cloned=completed(&runtime,"clone","repo_clone",json!({"repo":"ethereumdegen/reclipr"})).await;
    assert!(!cloned.is_error,"{:?}",cloned.content);
    assert_eq!(cloned.content["head"]["subject"],"Add clip trimming");
    let row=sqlx::query("SELECT project_id,workspace_id,repo,dir,default_branch,created_by_session,lease_session_id,run_id,call_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'").bind(fake.workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(row.get::<Uuid,_>("project_id"),f.project_id);assert_eq!(row.get::<Uuid,_>("workspace_id"),fake.workspace);
    assert_eq!(row.get::<Option<String>,_>("repo").as_deref(),Some("ethereumdegen/reclipr"));assert_eq!(row.get::<String,_>("dir"),"reclipr");
    assert_eq!(row.get::<Option<String>,_>("default_branch").as_deref(),Some("main"));assert_eq!(row.get::<Uuid,_>("created_by_session"),session);
    assert_eq!(row.get::<Option<Uuid>,_>("lease_session_id"),None);assert_eq!(row.get::<Option<Uuid>,_>("run_id"),Some(run));assert_eq!(row.get::<Option<String>,_>("call_id").as_deref(),Some("clone"));
    let recorded:i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_recorded'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(recorded,1);

    let log=completed(&runtime,"log","git",json!({"op":"log","limit":5,"repo":"ethereumdegen/reclipr"})).await;
    assert!(!log.is_error&&log.content["output"].as_str().unwrap().contains("Add clip trimming"),"{:?}",log.content);
    let show=completed(&runtime,"show","git",json!({"op":"show","repo":"ethereumdegen/reclipr"})).await;
    assert!(show.content["output"].as_str().unwrap().contains("src/clips.rs"),"{:?}",show.content);
    let read=completed(&runtime,"agents","read",json!({"repo":"reclipr","path":"AGENTS.md"})).await;
    assert!(read.content["content"].as_str().unwrap().contains("Run the tests"),"{:?}",read.content);
    assert_eq!(fake.branches("reclipr"),vec!["main"],"read-only inspection creates no branch");
    let context=runtime.binding().await.unwrap();
    assert_eq!(context.checkouts.iter().find(|c| c.dir=="reclipr").unwrap().branch,None);

    // A checkout recorded in a workspace this session is not attached to is not its authority.
    sqlx::query("INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session,run_id,call_id) VALUES($1,$2,'acme/other','other',$3,$4,'foreign')")
        .bind(f.project_id).bind(Uuid::new_v4()).bind(other).bind(Uuid::new_v4()).execute(&f.pool).await.unwrap();
    for (id,repo) in [("never-cloned","acme/secret"),("foreign","acme/other")] {
        let refused=completed(&runtime,id,"read",json!({"repo":repo,"path":"README.md"})).await;
        assert!(refused.is_error&&refused.content["error"].as_str().unwrap().contains("repo_clone"),"{:?}",refused.content);
    }
    assert!(fake.requests_to("POST","/exec").iter().all(|body| body["repo"]=="reclipr"),"refused repositories never reach Buildr");

    let wrote=completed(&runtime,"write","write",json!({"repo":"reclipr","path":"NOTES.md","content":"notes\n"})).await;
    assert!(!wrote.is_error,"{:?}",wrote.content);
    let committed=completed(&runtime,"commit","git",json!({"op":"commit","message":"Add notes","repo":"reclipr"})).await;
    assert!(!committed.is_error,"{:?}",committed.content);
    let branch=format!("starkbot/{session}");
    assert_eq!(fake.git("reclipr",&["symbolic-ref","--short","HEAD"]),branch);
    let stored:Option<String>=sqlx::query_scalar("SELECT branch FROM checkout_branches WHERE session_id=$1 AND workspace_id=$2 AND dir='reclipr'").bind(session).bind(fake.workspace).fetch_optional(&f.pool).await.unwrap();
    assert_eq!(stored,Some(branch.clone()));
    let lease:Option<Uuid>=sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'").bind(fake.workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(lease,Some(session),"the first write took the working-tree lease");

    // Publish is not granted: the push waits for exact approval bound to this checkout and branch.
    let push=ToolCall{id:"push".into(),name:"git".into(),arguments:json!({"op":"push","repo":"reclipr"})};
    assert!(matches!(runtime.tool(&push,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let binding:Value=sqlx::query_scalar("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='push'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(binding["target"],json!({"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":branch}));
    assert_eq!(binding["workspace_id"],json!(fake.workspace));
    assert!(fake.state.lock().unwrap().pushed.is_empty());

    // Releasing detaches the session and frees its clean lease; the bot keeps its checkouts.
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE approvals SET status='expired' WHERE run_id=$1").bind(run).execute(&f.pool).await.unwrap();
    let(status,body)=f.request("GET",&format!("/sessions/{session}/checkouts"),Some(&f.key),None).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{body}");
    assert_eq!(body,json!([{"repo":null,"dir":"app","branch":null,"default_branch":null,"lease_session_id":null},
        {"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":branch,"default_branch":"main","lease_session_id":session}]));
    let(status,body)=f.request("POST",&format!("/sessions/{session}/release-workspace"),Some(&f.key),Some(json!({}))).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{body}");
    let left:Vec<(String,Option<Uuid>)>=sqlx::query_as("SELECT dir,lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 ORDER BY dir").bind(fake.workspace).fetch_all(&f.pool).await.unwrap();
    assert_eq!(left,vec![("app".into(),None),("reclipr".into(),None)]);
    let(status,body)=f.request("GET",&format!("/sessions/{session}/checkouts"),Some(&f.key),None).await;
    assert_eq!((status,body),(axum::http::StatusCode::OK,json!([])),"a detached session has no checkout authority");
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn approval_for_a_checkout_write_binds_the_resolved_repository() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=bound_session(&mut f,&fake).await;
    sqlx::query("UPDATE project_settings SET policy=$2 WHERE project_id=$1")
        .bind(f.project_id).bind(serde_json::to_value(Policy::default()).unwrap()).execute(&f.pool).await.unwrap();
    let(runtime,run)=runtime(&f,session).await;
    let clone=ToolCall{id:"clone".into(),name:"repo_clone".into(),arguments:json!({"repo":"ethereumdegen/reclipr"})};
    assert!(matches!(runtime.tool(&clone,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let binding:Value=sqlx::query_scalar("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='clone'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(binding["target"],json!({"repo":"ethereumdegen/reclipr"}));
    for removed in ["repo","branch","source_dir"] {
        assert!(binding.get(removed).is_none(),"sessions pin no {removed}");
    }
    assert!(fake.requests_to("POST","/clone").is_empty(),"approval precedes the clone");
    // A write to the unpublished app checkout binds that checkout (no remote, no branch).
    let write=ToolCall{id:"write-app".into(),name:"write".into(),arguments:json!({"repo":"app","path":"index.html","content":"hi\n"})};
    assert!(matches!(runtime.tool(&write,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let binding:Value=sqlx::query_scalar("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='write-app'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(binding["target"],json!({"repo":null,"dir":"app","branch":null}));
    // Non-repository tools keep their pre-checkout binding shape (stable digests).
    let wake=ToolCall{id:"wake".into(),name:"workspace_wake".into(),arguments:json!({})};
    assert!(matches!(runtime.tool(&wake,&CancellationToken::new()).await.unwrap(),ToolAction::AwaitingInput(_)));
    let binding:Value=sqlx::query_scalar("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='wake'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert!(binding.get("target").is_none());
    drop(fake);f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn workspace_checkouts_are_tenant_isolated_and_constrained() {
    let f=Fixture::new().await;let session=f.session().await;let workspace=Uuid::new_v4();
    let insert="INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session,run_id,call_id) VALUES($1,$2,$3,$4,$5,$6,'c')";
    sqlx::query(insert).bind(f.project_id).bind(workspace).bind("owner/repo").bind("repo").bind(session).bind(Uuid::new_v4())
        .execute(&f.pool).await.unwrap();
    for (repo,dir) in [(Some("owner/x"),".."),(Some("not a repo"),"x"),(Some("owner/repo"),"repo-2"),(Some("owner/other"),"repo"),(None,"unpublished")] {
        assert!(sqlx::query(insert).bind(f.project_id).bind(workspace).bind(repo).bind(dir).bind(session).bind(Uuid::new_v4())
            .execute(&f.pool).await.is_err(),"{repo:?} {dir}");
    }
    // Only the app checkout may lack a remote; a recording run and call come together.
    assert!(sqlx::query("INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session,run_id,call_id) VALUES($1,$2,NULL,'app',$3,NULL,'c')")
        .bind(f.project_id).bind(workspace).bind(session).execute(&f.pool).await.is_err(),"run_id and call_id are set together");
    sqlx::query("INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session) VALUES($1,$2,NULL,'app',$3)")
        .bind(f.project_id).bind(workspace).bind(session).execute(&f.pool).await.unwrap();
    let branch="INSERT INTO checkout_branches(project_id,session_id,workspace_id,dir,branch) VALUES($1,$2,$3,$4,$5)";
    for (dir,name) in [("repo","main".to_owned()),("repo",format!("starkbot/{}",Uuid::new_v4())),("missing",format!("starkbot/{session}"))] {
        assert!(sqlx::query(branch).bind(f.project_id).bind(session).bind(workspace).bind(dir).bind(&name)
            .execute(&f.pool).await.is_err(),"{dir} {name}");
    }
    sqlx::query(branch).bind(f.project_id).bind(session).bind(workspace).bind("repo").bind(format!("starkbot/{session}"))
        .execute(&f.pool).await.unwrap();
    let other=f.project().await;
    let mut tx=store::tenant_tx(&f.runtime,other).await.unwrap();
    for table in ["workspace_checkouts","checkout_branches","bot_workspaces"] {
        let visible:i64=sqlx::query_scalar(&format!("SELECT count(*) FROM {table}")).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(visible,0,"another tenant cannot see {table}");
    }
    assert!(sqlx::query(insert).bind(f.project_id).bind(Uuid::new_v4()).bind("owner/new").bind("new").bind(session).bind(Uuid::new_v4())
        .execute(&mut *tx).await.is_err(),"another tenant cannot write checkouts");
    drop(tx);
    let mut tx=store::tenant_tx(&f.runtime,f.project_id).await.unwrap();
    let mine=store::workspace_checkouts(&mut tx,session,Some(workspace)).await.unwrap();
    assert_eq!(mine.len(),2);
    let repo=mine.iter().find(|c| c.dir=="repo").unwrap();
    assert_eq!(repo.repo.as_deref(),Some("owner/repo"));assert_eq!(repo.branch,Some(format!("starkbot/{session}")));
    let app=mine.iter().find(|c| c.dir=="app").unwrap();
    assert_eq!((app.repo.as_deref(),app.branch.as_deref()),(None,None));
    let seen_by_other=store::workspace_checkouts(&mut tx,Uuid::new_v4(),Some(workspace)).await.unwrap();
    assert!(seen_by_other.iter().all(|c| c.branch.is_none()),"branches are per session");
    assert!(store::workspace_checkouts(&mut tx,session,Some(Uuid::new_v4())).await.unwrap().is_empty(),"checkouts are scoped to the bound workspace");
    tx.commit().await.unwrap();
    f.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn repository_skill_invocation_resolves_its_checkout_when_several_are_cloned() {
    let mut f=Fixture::new().await;let fake=FakeBuildr::start().await;
    let session=bound_session(&mut f,&fake).await;
    let(runtime,_)=runtime(&f,session).await;
    for (repo,skill) in [("ethereumdegen/reclipr","clip-review"),("acme/api","api-deploy")] {
        let dir=repo.rsplit('/').next().unwrap();
        let cloned=completed(&runtime,&format!("clone-{dir}"),"repo_clone",json!({"repo":repo})).await;
        assert!(!cloned.is_error,"{:?}",cloned.content);
        let path=fake.dir(dir).join(format!(".starkbot/skills/{skill}"));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("SKILL.md"),format!("---\nname: {skill}\ndescription: {skill} steps\n---\n# {skill} body\n")).unwrap();
        // The bootstrap's skill list, persisted like the agent loop does.
        let call=ToolCall{id:format!("list-{dir}"),name:"skill".into(),arguments:json!({"op":"list","repo":dir})};
        let mut assistant=starkbot_core::Message::text("assistant","");assistant.tool_calls.push(call.clone());
        runtime.save_message(&assistant).await.unwrap();
        let listed=completed(&runtime,&call.id,"skill",call.arguments.clone()).await;
        assert_eq!(listed.content["repo"],dir);
        assert!(listed.content["skills"].as_array().unwrap().iter().any(|s| s["name"]==skill),"{:?}",listed.content);
        let mut result=starkbot_core::Message::text("tool",serde_json::to_string(&listed).unwrap());
        result.tool_call_id=Some(call.id.clone());
        runtime.save_message(&result).await.unwrap();
    }
    // Both checkouts' skills stay invocable, not only the latest list.
    let(status,available)=f.request("GET",&format!("/sessions/{session}/skills"),Some(&f.read_key),None).await;
    assert_eq!(status,axum::http::StatusCode::OK,"{available}");
    let names:Vec<&str>=available.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"clip-review")&&names.contains(&"api-deploy"),"{names:?}");
    // `/skill:<name>` injects a load without repo; it resolves the unique defining checkout.
    for (skill,dir) in [("api-deploy","api"),("clip-review","reclipr")] {
        let loaded=completed(&runtime,&format!("load-{skill}"),"skill",json!({"op":"load","name":skill})).await;
        assert!(!loaded.is_error,"{:?}",loaded.content);
        assert_eq!(loaded.content["repo"],dir);
        assert!(loaded.content["body"].as_str().unwrap().contains(&format!("# {skill} body")));
    }
    let missing=completed(&runtime,"load-missing","skill",json!({"op":"load","name":"nowhere"})).await;
    assert!(missing.is_error);
    drop(fake);f.cleanup().await;
}
