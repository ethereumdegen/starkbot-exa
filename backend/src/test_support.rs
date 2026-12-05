//! Test-only authenticated consumers on a fresh database and restricted runtime role.
//! TEST_DATABASE_URL must point at a disposable cluster; no production env fallback.
use crate::{AppState, config::Config};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::str::FromStr;
use tower::ServiceExt;
use uuid::Uuid;

struct DatabaseGuard {
    options: PgConnectOptions,
    database: String,
    role: String,
    cleaned: bool,
}
impl DatabaseGuard {
    async fn clean(&mut self) -> Result<(), sqlx::Error> {
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(self.options.clone())
            .await?;
        sqlx::query(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.database
        ))
        .execute(&admin)
        .await?;
        sqlx::query(&format!("DROP ROLE IF EXISTS {}", self.role))
            .execute(&admin)
            .await?;
        self.cleaned = true;
        admin.close().await;
        Ok(())
    }
}
impl Drop for DatabaseGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        let mut guard = Self {
            options: self.options.clone(),
            database: self.database.clone(),
            role: self.role.clone(),
            cleaned: false,
        };
        // A fresh connection on a separate runtime avoids depending on the
        // panicking test's reactor or waiting for its still-borrowed pool.
        let cleanup = std::thread::spawn(move || {
            let executor = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            executor.block_on(async {
                let result =
                    tokio::time::timeout(std::time::Duration::from_secs(10), guard.clean()).await;
                if !matches!(result, Ok(Ok(()))) {
                    eprintln!("fixture database cleanup failed: {result:?}");
                }
                guard.cleaned = true;
            });
        });
        let _ = cleanup.join();
        self.cleaned = true;
    }
}

/// A fresh database with no migrations applied, for upgrade tests; dropped by `cleanup`
/// (or, on panic, by its guard).
pub(super) struct ScratchDatabase {
    pub pool: PgPool,
    guard: DatabaseGuard,
}
impl ScratchDatabase {
    pub async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL")
            .expect("TEST_DATABASE_URL is required: dedicated disposable PostgreSQL cluster");
        let options = PgConnectOptions::from_str(&url).expect("valid TEST_DATABASE_URL");
        let database = format!("sbe_scratch_{}", Uuid::new_v4().simple());
        let guard = DatabaseGuard {
            options: options.clone(),
            database: database.clone(),
            role: format!("sbe_scratch_role_{}", Uuid::new_v4().simple()),
            cleaned: false,
        };
        let admin = PgPoolOptions::new().max_connections(1).connect_with(options.clone()).await.unwrap();
        sqlx::query(&format!("CREATE DATABASE {database}")).execute(&admin).await.unwrap();
        admin.close().await;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.database(&database))
            .await
            .unwrap();
        Self { pool, guard }
    }
    pub async fn cleanup(self) {
        let Self { pool, mut guard } = self;
        pool.close().await;
        guard.clean().await.unwrap();
    }
}

pub(super) fn config() -> Config {
    Config {
        database_url: None,
        buildr_base_url: "http://127.0.0.1:9".into(),
        buildr_api_key: Some("bsk_test_server_secret_1234567890".into()),
        openai_key: Some("sk-test_server_secret_1234567890".into()),
        openai_base_url: "http://127.0.0.1:9/v1".into(),
        anthropic_key: None,
        anthropic_base_url: "https://api.anthropic.com/v1".into(),
        public_url: "http://localhost:5173".into(),
        google_client_id: Some("fixture-client".into()),
        google_client_secret: Some("fixture-secret".into()),
        encryption_key: Some(STANDARD.encode([17u8; 32])),
        secrets_encryption_key: Some(STANDARD.encode([18u8; 32])),
        redis_url: None,
        secure_cookies: false,
        max_turns: 4,
        context_bytes: 16_384,
        max_run_secs: 3600,
        secrets: vec![
            "bsk_test_server_secret_1234567890".into(),
            "sk-test_server_secret_1234567890".into(),
        ],
    }
}

#[derive(Clone)]
pub(super) struct Actor {
    pub user_id: Uuid,
    pub membership_id: Uuid,
    pub project_id: Uuid,
    pub key_id: Uuid,
    pub key: String,
    pub cookie: String,
    pub csrf: String,
    pub email: String,
}

pub(super) struct Fixture {
    pub state: AppState,
    pub router: Router,
    /// Migration-role connection, exclusively for fixture setup and assertions.
    pub pool: PgPool,
    pub runtime: PgPool,
    pub actor: Actor,
    pub key: String,
    pub read_key: String,
    pub project_id: Uuid,
    pub buildr_id: Uuid,
    pub provider_id: Uuid,
    remote: tokio::task::JoinHandle<()>,
    database_guard: DatabaseGuard,
}

impl Fixture {
    pub async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect(
            "TEST_DATABASE_URL is required: dedicated disposable PostgreSQL cluster with CREATEDB and CREATEROLE; DATABASE_URL is intentionally not used"
        );
        let options = PgConnectOptions::from_str(&url).expect("valid TEST_DATABASE_URL");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let suffix = Uuid::new_v4().simple().to_string();
        let database = format!("sbe_test_{suffix}");
        let role = format!("sbe_runtime_{suffix}");
        let project_id = Uuid::new_v4();
        let database_guard = DatabaseGuard {
            options: options.clone(),
            database: database.clone(),
            role: role.clone(),
            cleaned: false,
        };
        sqlx::query(&format!("CREATE DATABASE {database}"))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .connect_with(options.clone().database(&database))
            .await
            .unwrap();
        crate::MIGRATOR.run(&pool).await.unwrap();
        sqlx::query(&format!(
            "CREATE ROLE {role} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOBYPASSRLS"
        ))
        .execute(&admin)
        .await
        .unwrap();
        for command in [
            format!("GRANT USAGE ON SCHEMA public TO {role}"),
            format!("GRANT SELECT,INSERT,UPDATE,DELETE ON ALL TABLES IN SCHEMA public TO {role}"),
            format!("GRANT USAGE,SELECT ON ALL SEQUENCES IN SCHEMA public TO {role}"),
            format!("GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA public TO {role}"),
        ] {
            sqlx::query(&command).execute(&pool).await.unwrap();
        }
        let selected_role = role.clone();
        let runtime = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let statement = format!("SET ROLE {selected_role}");
                Box::pin(async move {
                    sqlx::query(&statement).execute(connection).await?;
                    Ok(())
                })
            })
            .connect_with(options.database(&database))
            .await
            .unwrap();
        Self::insert_project(&pool, project_id, "Fixture project").await;
        let actor = Self::insert_actor(&pool, project_id, "admin", "admin").await;
        sqlx::query("UPDATE projects SET created_by=$2 WHERE id=$1")
            .bind(project_id)
            .bind(actor.user_id)
            .execute(&pool)
            .await
            .unwrap();
        let read_key = Self::insert_key(&pool, &actor, "read").await.1;
        let remote_owner = Uuid::new_v4();
        let controller = Router::new().route(
            "/api/v1/whoami",
            axum::routing::get(move || async move { axum::Json(json!({"sub":remote_owner})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let remote = tokio::spawn(async move {
            axum::serve(listener, controller).await.unwrap();
        });
        let mut config = config();
        config.buildr_base_url = format!("http://{address}");
        let mut state = AppState::from_config(config);
        state.db = Some(runtime.clone());
        let buildr_id = Uuid::new_v4();
        let provider_id = Uuid::new_v4();
        for (id, kind, secret, metadata) in [
            (
                buildr_id,
                "buildr",
                "bsk_test_server_secret_1234567890",
                json!({"origin":format!("http://{address}"),"owner_subject":remote_owner.to_string()}),
            ),
            (
                provider_id,
                "openai",
                "sk-test_server_secret_1234567890",
                json!({"origin":"https://api.openai.com"}),
            ),
        ] {
            sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext,metadata,created_by) VALUES($1,$2,$3,'Fixture connection',$4,$5,$6)")
                .bind(id).bind(project_id).bind(kind).bind(crate::integrations::encrypt_secret(&state,project_id,id,kind,secret).unwrap()).bind(metadata).bind(actor.user_id).execute(&pool).await.unwrap();
        }
        admin.close().await;
        Self {
            router: crate::routes(state.clone()),
            state,
            pool,
            runtime,
            key: actor.key.clone(),
            read_key,
            actor,
            project_id,
            buildr_id,
            provider_id,
            remote,
            database_guard,
        }
    }

    async fn insert_actor(pool: &PgPool, project_id: Uuid, role: &str, scope: &str) -> Actor {
        let user_id = Uuid::new_v4();
        let membership_id = Uuid::new_v4();
        let email = format!("{user_id}@example.test");
        sqlx::query("INSERT INTO users(id,email,display_name) VALUES($1,$2,'Fixture user')")
            .bind(user_id)
            .bind(&email)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO external_identities(user_id,issuer,subject) VALUES($1,'https://accounts.google.com',$2)")
            .bind(user_id).bind(format!("fixture-google-{user_id}")).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO project_memberships(id,project_id,user_id,role) VALUES($1,$2,$3,$4)",
        )
        .bind(membership_id)
        .bind(project_id)
        .bind(user_id)
        .bind(role)
        .execute(pool)
        .await
        .unwrap();
        let cookie = format!("test_session_{}", Uuid::new_v4().simple());
        let csrf = crate::auth::key_hash(&format!("csrf:{cookie}"));
        sqlx::query("INSERT INTO auth_sessions(id,user_id,token_hash,csrf_hash,expires_at) VALUES($1,$2,$3,$4,now()+interval '1 hour')").bind(Uuid::new_v4()).bind(user_id).bind(crate::auth::key_hash(&cookie)).bind(crate::auth::key_hash(&csrf)).execute(pool).await.unwrap();
        let mut actor = Actor {
            user_id,
            membership_id,
            project_id,
            key_id: Uuid::nil(),
            key: String::new(),
            cookie,
            csrf,
            email,
        };
        let (id, key) = Self::insert_key(pool, &actor, scope).await;
        actor.key_id = id;
        actor.key = key;
        actor
    }

    async fn insert_key(pool: &PgPool, actor: &Actor, scope: &str) -> (Uuid, String) {
        let id = Uuid::new_v4();
        let key = format!("sbe_test_{}", Uuid::new_v4().simple());
        sqlx::query("INSERT INTO api_keys(id,name,key_hash,scope,project_id,user_id,membership_id,membership_version,expires_at) VALUES($1,'Fixture key',$2,$3,$4,$5,$6,1,now()+interval '1 hour')")
            .bind(id).bind(crate::auth::key_hash(&key)).bind(scope).bind(actor.project_id).bind(actor.user_id).bind(actor.membership_id).execute(pool).await.unwrap();
        (id, key)
    }

    pub async fn actor(&self, project_id: Uuid, role: &str, scope: &str) -> Actor {
        Self::insert_actor(&self.pool, project_id, role, scope).await
    }
    pub async fn additional_key(&self, actor: &Actor, scope: &str) -> String {
        Self::insert_key(&self.pool, actor, scope).await.1
    }
    pub async fn single_runtime(&self) -> PgPool {
        let role = self.database_guard.role.clone();
        PgPoolOptions::new()
            .max_connections(1)
            .after_connect(move |connection, _| {
                let command = format!("SET ROLE {role}");
                Box::pin(async move {
                    sqlx::query(&command).execute(connection).await?;
                    Ok(())
                })
            })
            .connect_with((*self.runtime.connect_options()).clone())
            .await
            .unwrap()
    }
    /// A bot and its agent-context project (the only kind of project).
    async fn insert_project(pool: &PgPool, id: Uuid, name: &str) {
        sqlx::query("INSERT INTO bots(id,name,color) VALUES($1,$2,'#7c9cff')")
            .bind(id).bind(name).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO projects(id,name,bot_id) VALUES($1,$2,$1)")
            .bind(id).bind(name).execute(pool).await.unwrap();
    }
    pub async fn project(&self) -> Uuid {
        let id = Uuid::new_v4();
        Self::insert_project(&self.pool, id, "Other project").await;
        id
    }
    /// Record `workspace` as the fixture bot's workspace (owned by the fixture Buildr
    /// connection, with its unpublished `app` checkout) and attach `session` to it.
    pub async fn bind_workspace(&self, session: Uuid, workspace: Uuid) {
        // The tombstone trigger fires before ON CONFLICT: record the workspace only once.
        sqlx::query("INSERT INTO bot_workspaces(project_id,workspace_id,integration_id,integration_version,created_by_session) SELECT $1,$2,$3,1,$4 WHERE NOT EXISTS(SELECT 1 FROM bot_workspaces WHERE project_id=$1)")
            .bind(self.project_id).bind(workspace).bind(self.buildr_id).bind(session).execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO workspace_checkouts(project_id,workspace_id,repo,dir,created_by_session) VALUES($1,$2,NULL,'app',$3) ON CONFLICT DO NOTHING")
            .bind(self.project_id).bind(workspace).bind(session).execute(&self.pool).await.unwrap();
        sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1")
            .bind(session).bind(workspace).execute(&self.pool).await.unwrap();
    }
    pub fn path(&self, path: &str) -> String {
        format!("/api/v2/projects/{}{path}", self.project_id)
    }
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let path = if path.starts_with("/api/")
            || path.starts_with("/auth/")
            || path.starts_with("/health/")
        {
            path.to_owned()
        } else {
            self.path(path)
        };
        let mut headers = vec![];
        if let Some(key) = key {
            headers.push(("authorization", format!("Bearer {key}")));
        }
        self.request_headers(method, &path, &headers, body).await
    }
    pub async fn browser(
        &self,
        actor: &Actor,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let path = if path.starts_with("/api/") || path.starts_with("/auth/") {
            path.to_owned()
        } else {
            format!("/api/v2/projects/{}{path}", actor.project_id)
        };
        self.request_headers(
            method,
            &path,
            &[
                ("cookie", format!("starkbot_session={}", actor.cookie)),
                ("x-csrf-token", actor.csrf.clone()),
            ],
            body,
        )
        .await
    }
    pub async fn request_headers(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let body = match body {
            Some(value) => {
                request = request.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&bytes)}));
        (status, body)
    }
    pub async fn command_as(
        &self,
        actor: &Actor,
        id: Uuid,
        operation: &str,
        resource: Uuid,
        payload: Value,
    ) -> (StatusCode, Value) {
        self.request(
            "POST",
            &format!("/api/v2/projects/{}/commands", actor.project_id),
            Some(&actor.key),
            Some(json!({"id":id,"operation":operation,"resource_id":resource,"payload":payload})),
        )
        .await
    }
    pub async fn command(&self, operation: &str, resource: Uuid, payload: Value) -> Value {
        let (status, body) = self
            .command_as(&self.actor, Uuid::new_v4(), operation, resource, payload)
            .await;
        assert!(status.is_success(), "{operation}: {status}: {body}");
        body
    }
    pub async fn session(&self) -> Uuid {
        let (status, body) = self.request("POST", "/sessions", Some(&self.key), Some(json!({"provider":"openai","model":"test-model","policy":starkbot_core::Policy::default()}))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        serde_json::from_value(body["id"].clone()).unwrap()
    }
    pub async fn running_run(&self, session: Uuid, run: Uuid, fence: i64) {
        sqlx::query("INSERT INTO runs(id,session_id,project_id,user_id,membership_id,membership_version,credential_id,credential_kind,integration_id,integration_version,provider_integration_id,provider_integration_version,status,fence) VALUES($1,$2,$3,$4,$5,1,$6,'api_key',$7,1,$8,1,'running',$9)")
            .bind(run).bind(session).bind(self.project_id).bind(self.actor.user_id).bind(self.actor.membership_id).bind(self.actor.key_id)
            .bind(self.buildr_id).bind(self.provider_id).bind(fence).execute(&self.pool).await.unwrap();
    }
    pub async fn controller_origin(&mut self, origin: &str) {
        let mut config = (*self.state.config).clone();
        config.buildr_base_url = origin.to_owned();
        self.state.config = std::sync::Arc::new(config);
        sqlx::query("UPDATE project_integrations SET metadata=jsonb_set(metadata,'{origin}',to_jsonb($2::text)) WHERE id=$1")
            .bind(self.buildr_id).bind(origin).execute(&self.pool).await.unwrap();
        self.router = crate::routes(self.state.clone());
    }
    pub async fn cleanup(mut self) {
        self.state.shutdown.cancel();
        self.remote.abort();
        self.runtime.close().await;
        self.pool.close().await;
        self.database_guard.clean().await.unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.shutdown.cancel();
        self.remote.abort();
    }
}
