//! Greenfield schema guarantees, exercised only on disposable test databases.
use super::test_support::Fixture;
use sqlx::Row;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_schema_has_no_parent_tenant_or_generated_container() {
    let f = Fixture::new().await;
    let parent_tables: i64 = sqlx::query_scalar("SELECT count(*) FROM information_schema.tables WHERE table_schema='public' AND (table_name='organizations' OR table_name LIKE 'org_%' OR table_name LIKE 'legacy_%')")
        .fetch_one(&f.pool).await.unwrap();
    assert_eq!(parent_tables, 0);
    let parent_columns: i64 = sqlx::query_scalar("SELECT count(*) FROM information_schema.columns WHERE table_schema='public' AND column_name='org_id'")
        .fetch_one(&f.pool).await.unwrap();
    assert_eq!(parent_columns, 0);
    let projects: i64 = sqlx::query_scalar("SELECT count(*) FROM projects")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        projects, 1,
        "installation must not manufacture import tenants"
    );
    let session_project_nullable: String = sqlx::query_scalar("SELECT is_nullable FROM information_schema.columns WHERE table_schema='public' AND table_name='sessions' AND column_name='project_id'")
        .fetch_one(&f.pool).await.unwrap();
    assert_eq!(session_project_nullable, "NO");
    let bot_nullable: String = sqlx::query_scalar("SELECT is_nullable FROM information_schema.columns WHERE table_schema='public' AND table_name='projects' AND column_name='bot_id'")
        .fetch_one(&f.pool).await.unwrap();
    assert_eq!(bot_nullable, "NO", "every project is a bot's agent context");
    let source_columns: Vec<String> = sqlx::query_scalar("SELECT table_name||'.'||column_name FROM information_schema.columns WHERE table_schema='public' AND ((table_name='projects' AND column_name IN ('repo','source_kind','is_agent_context')) OR (table_name='sessions' AND column_name IN ('repo','branch','bot_workspace'))) ORDER BY 1")
        .fetch_all(&f.pool).await.unwrap();
    assert!(source_columns.is_empty(), "removed source columns remain: {source_columns:?}");
    let child_projects: Option<String> = sqlx::query_scalar("SELECT to_regproc('starkbot_bot_projects')::text").fetch_one(&f.pool).await.unwrap();
    assert_eq!(child_projects, None);
    let source_results: Vec<String> = sqlx::query_scalar("SELECT proname::text FROM pg_proc WHERE proname IN ('starkbot_projects','starkbot_bots') AND proargnames && ARRAY['repo','source_kind']")
        .fetch_all(&f.pool).await.unwrap();
    assert!(source_results.is_empty(), "directories still return sources: {source_results:?}");
    let unbotted = sqlx::query("INSERT INTO projects(id,name) VALUES($1,'No bot')")
        .bind(Uuid::new_v4()).execute(&f.pool).await.unwrap_err();
    assert_eq!(unbotted.as_database_error().and_then(|e| e.code()).as_deref(), Some("23502"));
    let second = sqlx::query("INSERT INTO projects(id,name,bot_id) VALUES($1,'Second context',$2)")
        .bind(Uuid::new_v4()).bind(f.project_id).execute(&f.pool).await.unwrap_err();
    assert_eq!(second.as_database_error().and_then(|e| e.code()).as_deref(), Some("23505"), "a bot has exactly one project");
    let missing_rls: Vec<String> = sqlx::query_scalar("SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_attribute a ON a.attrelid=c.oid AND a.attname='project_id' AND NOT a.attisdropped WHERE n.nspname='public' AND c.relkind='r' AND c.relname<>'device_authorizations' AND NOT c.relrowsecurity ORDER BY c.relname")
        .fetch_all(&f.pool).await.unwrap();
    assert!(
        missing_rls.is_empty(),
        "unprotected tenant tables: {missing_rls:?}"
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn default_channel_is_stable_and_does_not_preclude_ordinary_channels() {
    let f = Fixture::new().await;
    let default: Uuid =
        sqlx::query_scalar("SELECT id FROM channels WHERE project_id=$1 AND is_default")
            .bind(f.project_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let ordinary = Uuid::new_v4();
    sqlx::query("INSERT INTO channels(id,project_id,name,created_by) VALUES($1,$2,'Planning',$3)")
        .bind(ordinary)
        .bind(f.project_id)
        .bind(f.actor.user_id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE projects SET name='Renamed project' WHERE id=$1")
        .bind(f.project_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let row = sqlx::query("SELECT id,name FROM channels WHERE project_id=$1 AND is_default")
        .bind(f.project_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<Uuid, _>("id"), default);
    assert_eq!(row.get::<String, _>("name"), "Renamed project");
    let name: String = sqlx::query_scalar("SELECT name FROM channels WHERE id=$1")
        .bind(ordinary)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(name, "Planning");
    let duplicate = sqlx::query(
        "INSERT INTO channels(id,project_id,name,is_default) VALUES($1,$2,'Other default',true)",
    )
    .bind(Uuid::new_v4())
    .bind(f.project_id)
    .execute(&f.pool)
    .await
    .unwrap_err();
    assert_eq!(
        duplicate.as_database_error().unwrap().code().as_deref(),
        Some("23505")
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn persisted_run_funding_cannot_reference_another_project() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let other = f.project().await;
    let connection = Uuid::new_v4();
    let ciphertext = crate::integrations::encrypt_secret(
        &f.state,
        other,
        connection,
        "openai",
        "sk-test_foreign_connection_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext) VALUES($1,$2,'openai','Foreign encrypted connection',$3)")
        .bind(connection).bind(other).bind(ciphertext).execute(&f.pool).await.unwrap();
    let crossed = sqlx::query("INSERT INTO runs(id,project_id,session_id,status,provider_integration_id,provider_integration_version) VALUES($1,$2,$3,'succeeded',$4,1)")
        .bind(Uuid::new_v4()).bind(f.project_id).bind(session).bind(connection).execute(&f.pool).await.unwrap_err();
    assert_eq!(
        crossed.as_database_error().unwrap().code().as_deref(),
        Some("23503")
    );
    let crossed_session = sqlx::query(
        "INSERT INTO runs(id,project_id,session_id,status) VALUES($1,$2,$3,'succeeded')",
    )
    .bind(Uuid::new_v4())
    .bind(other)
    .bind(session)
    .execute(&f.pool)
    .await
    .unwrap_err();
    assert_eq!(
        crossed_session
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("23503")
    );
    f.cleanup().await;
}
