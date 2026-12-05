//! Upgrade migrations on scratch databases: each migration's SQL is applied directly so
//! data can be seeded between versions.
use super::test_support::ScratchDatabase;
use serde_json::json;
use sqlx::PgPool;
use starkbot_core::Policy;
use uuid::Uuid;

/// `(project_id, repo, dir, created_by_session, run_id, call_id)` of a checkout row.
type CheckoutRow = (Uuid, Option<String>, String, Uuid, Option<Uuid>, Option<String>);
async fn apply(pool:&PgPool,versions:std::ops::Range<i64>)->Result<(),sqlx::Error> {
    for migration in crate::MIGRATOR.iter().filter(|m| versions.contains(&m.version)&&!m.migration_type.is_down_migration()) {
        sqlx::raw_sql(&migration.sql).execute(pool).await?;
    }
    Ok(())
}
fn policy()->serde_json::Value { serde_json::to_value(Policy::default()).unwrap() }
/// A bot and its agent-context project, as of 0007.
async fn bot(pool:&PgPool)->Uuid {
    let id=Uuid::new_v4();
    sqlx::query("INSERT INTO bots(id,name,color) VALUES($1,'Bot','#7c9cff')").bind(id).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO projects(id,name,bot_id,is_agent_context) VALUES($1,'Agent',$1,true)").bind(id).execute(pool).await.unwrap();
    id
}
async fn refused(pool:&PgPool)->String {
    let error=apply(pool,8..9).await.expect_err("0008 must refuse").to_string();
    assert!(error.contains("migration 0008 refused"),"{error}");
    error
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn migration_0007_moves_session_checkouts_forward() {
    let scratch=ScratchDatabase::new().await;let pool=&scratch.pool;
    apply(pool,1..7).await.unwrap();
    let (project,session,workspace)=(Uuid::new_v4(),Uuid::new_v4(),Uuid::new_v4());
    sqlx::query("INSERT INTO projects(id,name) VALUES($1,'Agent')").bind(project).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO sessions(id,project_id,repo,policy,workspace_id) VALUES($1,$2,'',$3,$4)")
        .bind(session).bind(project).bind(policy()).bind(workspace).execute(pool).await.unwrap();
    for (repo,dir,branch) in [("ethereumdegen/reclipr","reclipr",Some(format!("starkbot/{session}"))),("acme/api","api",None)] {
        sqlx::query("INSERT INTO session_checkouts(project_id,session_id,workspace_id,repo,dir,branch,run_id,call_id) VALUES($1,$2,$3,$4,$5,$6,$7,'clone')")
            .bind(project).bind(session).bind(workspace).bind(repo).bind(dir).bind(branch).bind(Uuid::new_v4()).execute(pool).await.unwrap();
    }
    apply(pool,7..8).await.unwrap();
    let moved:Vec<(String,Uuid,Option<Uuid>,Option<String>)>=sqlx::query_as("SELECT repo,created_by_session,lease_session_id,default_branch FROM workspace_checkouts WHERE workspace_id=$1 ORDER BY dir")
        .bind(workspace).fetch_all(pool).await.unwrap();
    assert_eq!(moved,vec![("acme/api".into(),session,Some(session),None),("ethereumdegen/reclipr".into(),session,Some(session),None)],
        "rows keep their dirs, and the cloning session keeps its possibly dirty tree's lease");
    let branches:Vec<(Uuid,String,String)>=sqlx::query_as("SELECT session_id,dir,branch FROM checkout_branches").fetch_all(pool).await.unwrap();
    assert_eq!(branches,vec![(session,"reclipr".into(),format!("starkbot/{session}"))]);
    let dropped:Option<String>=sqlx::query_scalar("SELECT to_regclass('public.session_checkouts')::text").fetch_one(pool).await.unwrap();
    assert_eq!(dropped,None);
    scratch.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn migration_0008_refuses_child_projects_without_dropping_them() {
    let scratch=ScratchDatabase::new().await;let pool=&scratch.pool;
    apply(pool,1..8).await.unwrap();
    let parent=bot(pool).await;let child=Uuid::new_v4();
    sqlx::query("INSERT INTO projects(id,name,bot_id,is_agent_context) VALUES($1,'Child',$2,false)").bind(child).bind(parent).execute(pool).await.unwrap();
    let error=refused(pool).await;
    assert!(error.contains("not a bot's agent context"),"{error}");
    let kept:(i64,bool)=sqlx::query_as("SELECT count(*),bool_or(NOT is_agent_context) FROM projects WHERE id=$1").bind(child).fetch_one(pool).await.unwrap();
    assert_eq!(kept,(1,true),"a refused migration changes nothing");
    scratch.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn migration_0008_refuses_repository_pinned_sessions() {
    let scratch=ScratchDatabase::new().await;let pool=&scratch.pool;
    apply(pool,1..8).await.unwrap();
    let project=bot(pool).await;let session=Uuid::new_v4();
    sqlx::query("UPDATE projects SET source_kind='empty',repo=NULL WHERE id=$1").bind(project).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO sessions(id,project_id,repo,policy) VALUES($1,$2,'o/r',$3)").bind(session).bind(project).bind(policy()).execute(pool).await.unwrap();
    let error=refused(pool).await;
    assert!(error.contains("session(s) are bound to a repository"),"{error}");
    let repo:String=sqlx::query_scalar("SELECT repo FROM sessions WHERE id=$1").bind(session).fetch_one(pool).await.unwrap();
    assert_eq!(repo,"o/r");
    scratch.cleanup().await;
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn migration_0008_records_the_app_checkout_of_existing_bot_workspaces() {
    let scratch=ScratchDatabase::new().await;let pool=&scratch.pool;
    apply(pool,1..8).await.unwrap();
    let project=bot(pool).await;let (session,workspace,connection)=(Uuid::new_v4(),Uuid::new_v4(),Uuid::new_v4());
    sqlx::query("INSERT INTO sessions(id,project_id,repo,policy) VALUES($1,$2,'',$3)").bind(session).bind(project).bind(policy()).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext,metadata) VALUES($1,$2,'buildr','Buildr','ciphertext',$3)")
        .bind(connection).bind(project).bind(json!({})).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO bot_workspaces(project_id,workspace_id,integration_id,integration_version,created_by_session) VALUES($1,$2,$3,1,$4)")
        .bind(project).bind(workspace).bind(connection).bind(session).execute(pool).await.unwrap();
    sqlx::query("UPDATE sessions SET workspace_id=$2,bot_workspace=true WHERE id=$1").bind(session).bind(workspace).execute(pool).await.unwrap();
    apply(pool,8..9).await.unwrap();
    let app:Vec<CheckoutRow>=sqlx::query_as("SELECT project_id,repo,dir,created_by_session,run_id,call_id FROM workspace_checkouts WHERE workspace_id=$1")
        .bind(workspace).fetch_all(pool).await.unwrap();
    assert_eq!(app,vec![(project,None,"app".into(),session,None,None)]);
    let bound:Option<Uuid>=sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id=$1").bind(session).fetch_one(pool).await.unwrap();
    assert_eq!(bound,Some(workspace),"attached sessions stay attached");
    scratch.cleanup().await;
}

async fn run_skill_names(pool:&PgPool,project:Uuid)->Vec<String> {
    let mut tx=pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.project_id',$1,true)").bind(project.to_string()).execute(&mut *tx).await.unwrap();
    sqlx::query_scalar("SELECT name FROM starkbot_run_skills($1) ORDER BY name").bind(project).fetch_all(&mut *tx).await.unwrap()
}

#[tokio::test]
#[ignore="requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn migration_0013_derives_bot_authority_from_current_project_membership() {
    let scratch=ScratchDatabase::new().await;let pool=&scratch.pool;
    apply(pool,1..13).await.unwrap();
    let (project,creator,invited)=(Uuid::new_v4(),Uuid::new_v4(),Uuid::new_v4());
    sqlx::query("INSERT INTO bots(id,name,color) VALUES($1,'Bot','#7c9cff')").bind(project).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO projects(id,name,bot_id) VALUES($1,'Bot',$1)").bind(project).execute(pool).await.unwrap();
    // The creator was since removed from the project, but its creation-time bot admin row
    // stayed active; the invited member never got one.
    for (user,role,status,skill) in [(creator,"admin","removed","stale"),(invited,"member","active","kept")] {
        sqlx::query("INSERT INTO users(id,email,display_name) VALUES($1,$2,'User')").bind(user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO project_memberships(id,project_id,user_id,role,status) VALUES($1,$2,$3,$4,$5)")
            .bind(Uuid::new_v4()).bind(project).bind(user).bind(role).bind(status).execute(pool).await.unwrap();
        let skill_id=Uuid::new_v4();
        sqlx::query("INSERT INTO account_skills(id,owner_user_id,name,description,body) VALUES($1,$2,$3,'d','b')").bind(skill_id).bind(user).bind(skill).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO bot_skills(id,bot_id,skill_id,enabled,updated_by) VALUES($1,$2,$3,true,$4)")
            .bind(Uuid::new_v4()).bind(project).bind(skill_id).bind(user).execute(pool).await.unwrap();
    }
    sqlx::query("INSERT INTO bot_memberships(id,bot_id,user_id,role) VALUES($1,$2,$3,'admin')").bind(Uuid::new_v4()).bind(project).bind(creator).execute(pool).await.unwrap();
    assert_eq!(run_skill_names(pool,project).await,["stale"]);
    apply(pool,13..14).await.unwrap();
    assert_eq!(run_skill_names(pool,project).await,["kept"]);
    let dropped:Option<String>=sqlx::query_scalar("SELECT to_regclass('public.bot_memberships')::text").fetch_one(pool).await.unwrap();
    assert_eq!(dropped,None);
    scratch.cleanup().await;
}
