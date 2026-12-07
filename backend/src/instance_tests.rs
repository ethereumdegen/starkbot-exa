//! Instance-level resources over HTTP on SQLite: connections (verified upstream,
//! encrypted, pinned per run), budget and usage, bots (create/list/update without
//! projects), the secrets store with explicit bot grants, and account skills enabled per
//! bot (plus the `skill` tool over the transcript's repository index).
use crate::{
    auth_tests::{Auth, Browser, Fixture},
    db,
    exec_tests::{Exec, call, principal_of},
    integrations, skills, store,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_buildr::testing::FakeBuildr;
use starkbot_core::{Message, Policy, ToolResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn call_as(f: &Fixture, browser: &Browser, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let (status, _, body) = f.call(method, path, Auth::Browser(browser), body).await;
    (status, body)
}
async fn signed_in(f: &Fixture, email: &str) -> Browser {
    let (status, body, browser) = f.sign_in(email).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    browser.unwrap()
}
/// A signed-in user demoted to viewer.
async fn viewer(f: &Fixture, email: &str) -> Browser {
    let browser = signed_in(f, email).await;
    sqlx::query("UPDATE users SET role='viewer',version=version+1 WHERE email=$1").bind(email).execute(&f.state.db.writer).await.unwrap();
    browser
}
async fn instance_events(f: &Fixture, kind: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM realtime_events WHERE stream='instance' AND kind=$1").bind(kind).fetch_one(&f.state.db.reader).await.unwrap()
}

#[tokio::test]
async fn connections_are_verified_upstream_encrypted_pinned_per_run_and_budgeted() {
    let fake = FakeBuildr::start().await;
    let f = Fixture::new(&[("BUILDR_BASE_URL", fake.url.as_str()), ("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let member = signed_in(&f, "member@example.com").await;
    let secret = "bsk_live_connection_secret_1234567890";
    let input = json!({"kind":"buildr","name":"Buildr","secret":secret});
    assert_eq!(call_as(&f, &member, "POST", "/api/v3/integrations", Some(input.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call_as(&f, &admin, "POST", "/api/v3/integrations", Some(json!({"kind":"github","secret":"x"}))).await.0, StatusCode::BAD_REQUEST);
    // Changing connections is browser-only: an admin-scoped API key gets 403.
    let (_, _, key) = f.call("POST", "/api/v3/keys", Auth::Browser(&admin), Some(json!({"name":"admin key","scope":"admin"}))).await;
    let admin_key = key["key"].as_str().unwrap().to_owned();
    assert_eq!(f.call("POST", "/api/v3/integrations", Auth::Key(&admin_key), Some(input.clone())).await.0, StatusCode::FORBIDDEN);
    assert!(fake.requests_to("GET", "/api/v1/whoami").is_empty(), "refused before upstream verification");
    let (status, created) = call_as(&f, &admin, "POST", "/api/v3/integrations", Some(input.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let owner = fake.state.lock().unwrap().owner;
    assert_eq!((&created["kind"], &created["metadata"]["owner_subject"], &created["metadata"]["origin"]), (&json!("buildr"), &json!(owner), &json!(fake.url)));
    assert!(!created.to_string().contains(secret), "the secret is never returned");
    assert_eq!(fake.requests_to("GET", "/api/v1/whoami").len(), 1, "verified upstream before storage");
    let ciphertext: String = sqlx::query_scalar("SELECT secret_ciphertext FROM integrations WHERE kind='buildr'").fetch_one(&f.state.db.reader).await.unwrap();
    assert!(ciphertext.starts_with("v1:") && !ciphertext.contains(secret));
    assert_eq!(call_as(&f, &admin, "POST", "/api/v3/integrations", Some(input)).await.0, StatusCode::CONFLICT, "one live connection per kind");
    let (status, listed) = call_as(&f, &member, "GET", "/api/v3/integrations", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert!(listed[0].get("secret_ciphertext").is_none());
    assert_eq!(instance_events(&f, "integration.created").await, 1);
    let (_, models) = call_as(&f, &member, "GET", "/api/v3/models", None).await;
    assert!(models.is_object(), "{models}");

    // A run pins the live connections; the decrypted key reaches only the run's state.
    let admin_principal = principal_of(&f, &admin).await;
    let (bot, session, provider) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let now = db::ts(db::now());
    sqlx::query("INSERT INTO bots(id,name,color,created_at,updated_at) VALUES($1,'b','#000000',$2,$2)").bind(db::id(bot)).bind(&now).execute(&f.state.db.writer).await.unwrap();
    sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_at) VALUES($1,'openai','OpenAI',$2,'{}',$3)")
        .bind(db::id(provider)).bind(integrations::encrypt_secret(&f.state, provider, "openai", "sk-test_provider_key_1234567890").unwrap()).bind(&now)
        .execute(&f.state.db.writer).await.unwrap();
    sqlx::query("INSERT INTO sessions(id,bot_id,provider,model,policy,updated_at,created_at) VALUES($1,$2,'openai','test-model','{}',$3,$3)")
        .bind(db::id(session)).bind(db::id(bot)).bind(&now).execute(&f.state.db.writer).await.unwrap();
    let session_row = sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(db::id(session)).fetch_one(&f.state.db.reader).await.unwrap();
    let session = store::session(&session_row).unwrap();
    let mut tx = admin_principal.write(&f.state).await.unwrap();
    let run = store::insert_run(&mut tx, &session, &admin_principal, None).await.unwrap();
    tx.commit().await.unwrap();
    let pinned = integrations::state_for_run(&f.state, &session, run).await.unwrap();
    assert_eq!(pinned.config.buildr_api_key.as_deref(), Some(secret));
    assert_eq!(pinned.config.openai_key.as_deref(), Some("sk-test_provider_key_1234567890"));
    assert!(pinned.executor.is_some() && f.state.executor.is_none(), "the instance state holds no funding");
    let mut connection = f.state.db.reader.acquire().await.unwrap();
    assert!(store::run_authorized(&mut connection, run).await.unwrap());
    drop(connection);
    // Revoking the Buildr connection stops the run instead of switching its funding.
    let id = created["id"].as_str().unwrap();
    assert_eq!(call_as(&f, &member, "DELETE", &format!("/api/v3/integrations/{id}"), None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(f.call("DELETE", &format!("/api/v3/integrations/{id}"), Auth::Key(&admin_key), None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call_as(&f, &admin, "DELETE", &format!("/api/v3/integrations/{id}"), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(call_as(&f, &admin, "DELETE", &format!("/api/v3/integrations/{id}"), None).await.0, StatusCode::NOT_FOUND);
    let mut connection = f.state.db.reader.acquire().await.unwrap();
    assert!(!store::run_authorized(&mut connection, run).await.unwrap());
    drop(connection);
    let error = integrations::state_for_run(&f.state, &session, run).await.err().unwrap();
    assert!(error.2.contains("revoked or changed"), "{}", error.2);
    let (_, listed) = call_as(&f, &member, "GET", "/api/v3/integrations", None).await;
    assert_eq!(listed.as_array().unwrap().iter().map(|c| c["kind"].clone()).collect::<Vec<_>>(), [json!("openai")], "the revoked connection is not listed");

    // Budget, usage and the execution check.
    let (status, budget) = call_as(&f, &member, "GET", "/api/v3/budget", None).await;
    assert_eq!((status, budget), (StatusCode::OK, json!({"monthly_token_limit":null})));
    assert_eq!(call_as(&f, &member, "PUT", "/api/v3/budget", Some(json!({"monthly_token_limit":100}))).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call_as(&f, &admin, "PUT", "/api/v3/budget", Some(json!({"monthly_token_limit":100}))).await.0, StatusCode::OK);
    sqlx::query("UPDATE runs SET usage='{\"input_tokens\":60,\"output_tokens\":50,\"cache_read_tokens\":7,\"cache_write_tokens\":0}' WHERE id=$1")
        .bind(db::id(run)).execute(&f.state.db.writer).await.unwrap();
    let (_, usage) = call_as(&f, &member, "GET", "/api/v3/usage", None).await;
    assert_eq!((&usage["total_tokens"], &usage["cache_read_tokens"], &usage["limit_reached"]), (&json!(110), &json!(7), &json!(true)), "{usage}");
    let mut tx = f.state.db.write().await.unwrap();
    let refused = store::execution_allowed(&mut tx).await.unwrap_err().to_string();
    assert!(refused.contains("budget is exhausted"), "{refused}");
    drop(tx);
    let policy = Policy { allow_write: true, ..Policy::default() };
    assert_eq!(call_as(&f, &member, "PUT", "/api/v3/policy", Some(serde_json::to_value(&policy).unwrap())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call_as(&f, &admin, "PUT", "/api/v3/policy", Some(serde_json::to_value(&policy).unwrap())).await.0, StatusCode::OK);
    let (_, settings) = call_as(&f, &member, "GET", "/api/v3/settings", None).await;
    assert_eq!((&settings["policy"]["allow_write"], &settings["budget"]["monthly_token_limit"]), (&json!(true), &json!(100)));
    assert_eq!((instance_events(&f, "budget.updated").await, instance_events(&f, "policy.updated").await), (1, 1));
}

#[tokio::test]
async fn bots_are_instance_wide_and_managed_by_admins_or_their_creator() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (alice, bob) = (signed_in(&f, "alice@example.com").await, signed_in(&f, "bob@example.com").await);
    let reader = viewer(&f, "reader@example.com").await;
    let input = json!({"name":"  Alpha  ","color":"#112233"});
    assert_eq!(call_as(&f, &reader, "POST", "/api/v3/bots", Some(input.clone())).await.0, StatusCode::FORBIDDEN, "viewers create nothing");
    assert_eq!(call_as(&f, &alice, "POST", "/api/v3/bots", Some(json!({"name":"x","color":"112233"}))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call_as(&f, &alice, "POST", "/api/v3/bots", Some(json!({"name":"  ","color":"#112233"}))).await.0, StatusCode::BAD_REQUEST);
    let (status, bot) = call_as(&f, &alice, "POST", "/api/v3/bots", Some(input)).await;
    assert_eq!(status, StatusCode::CREATED, "{bot}");
    let alice_id = principal_of(&f, &alice).await.user_id;
    assert_eq!((&bot["name"], &bot["color"], &bot["created_by"]), (&json!("Alpha"), &json!("#112233"), &json!(alice_id)));
    // Control and admin API keys create bots too (evals and scripts); read keys don't.
    for (scope, expected) in [("read", StatusCode::FORBIDDEN), ("control", StatusCode::CREATED)] {
        let (status, key) = call_as(&f, &alice, "POST", "/api/v3/keys", Some(json!({"name":scope,"scope":scope}))).await;
        assert_eq!(status, StatusCode::OK, "{key}");
        let (status, _, created) =
            f.call("POST", "/api/v3/bots", Auth::Key(key["key"].as_str().unwrap()), Some(json!({"name":"Keyed","color":"#123456"}))).await;
        assert_eq!(status, expected, "{scope} key: {created}");
        if expected == StatusCode::CREATED {
            assert_eq!(created["created_by"], json!(alice_id), "the key's user owns the bot");
            let path = format!("/api/v3/bots/{}", created["id"].as_str().unwrap());
            assert_eq!(call_as(&f, &alice, "PATCH", &path, Some(json!({"name":"Keyed bot"}))).await.0, StatusCode::OK, "its creator manages it");
        }
    }
    let id = bot["id"].as_str().unwrap().to_owned();
    let (status, listed) = call_as(&f, &reader, "GET", "/api/v3/bots", None).await;
    assert_eq!((status, listed["bots"].as_array().unwrap().len()), (StatusCode::OK, 2), "every user sees every bot");
    assert_eq!(call_as(&f, &reader, "GET", &format!("/api/v3/bots/{id}"), None).await.1["name"], "Alpha");
    assert_eq!(call_as(&f, &reader, "GET", &format!("/api/v3/bots/{}", Uuid::new_v4()), None).await.0, StatusCode::NOT_FOUND);

    let path = format!("/api/v3/bots/{id}");
    assert_eq!(call_as(&f, &bob, "PATCH", &path, Some(json!({"name":"Bob's"}))).await.0, StatusCode::FORBIDDEN, "another member cannot rename it");
    assert_eq!(call_as(&f, &alice, "PATCH", &path, Some(json!({"color":"#zzzzzz"}))).await.0, StatusCode::BAD_REQUEST);
    let (status, recolored) = call_as(&f, &alice, "PATCH", &path, Some(json!({"color":"#abcdef"}))).await;
    assert_eq!((status, &recolored["color"], &recolored["name"]), (StatusCode::OK, &json!("#abcdef"), &json!("Alpha")));
    let (status, renamed) = call_as(&f, &admin, "PATCH", &path, Some(json!({"name":"Beta"}))).await;
    assert_eq!((status, &renamed["name"]), (StatusCode::OK, &json!("Beta")), "admins manage every bot");
    assert_eq!(call_as(&f, &admin, "PATCH", &format!("/api/v3/bots/{}", Uuid::new_v4()), Some(json!({"name":"x"}))).await.0, StatusCode::NOT_FOUND);
    // The creator loses it with control authority.
    sqlx::query("UPDATE users SET role='viewer',version=version+1 WHERE email='alice@example.com'").execute(&f.state.db.writer).await.unwrap();
    assert_eq!(call_as(&f, &alice, "PATCH", &path, Some(json!({"name":"Gamma"}))).await.0, StatusCode::FORBIDDEN);
    assert_eq!((instance_events(&f, "bot.created").await, instance_events(&f, "bot.updated").await), (2, 3));
}

#[tokio::test]
async fn secrets_reach_a_bot_only_through_an_explicit_grant() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (alice, bob) = (signed_in(&f, "alice@example.com").await, signed_in(&f, "bob@example.com").await);
    let (status, secret) = call_as(&f, &alice, "POST", "/api/v3/secrets", Some(json!({"name":"DEPLOY_TOKEN","value":"tok_super_secret"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{secret}");
    assert!(!secret.to_string().contains("tok_super_secret"));
    let stored: String = sqlx::query_scalar("SELECT ciphertext FROM secret_entries").fetch_one(&f.state.db.reader).await.unwrap();
    assert!(stored.starts_with("v1:") && !stored.contains("tok_super_secret"));
    assert_eq!(call_as(&f, &alice, "GET", "/api/v3/secrets", None).await.1.as_array().unwrap().len(), 1);
    assert_eq!(call_as(&f, &bob, "GET", "/api/v3/secrets", None).await.1, json!([]), "vaults are personal");
    let path = format!("/api/v3/secrets/{}", secret["id"].as_str().unwrap());
    assert_eq!(call_as(&f, &bob, "PUT", &path, Some(json!({"name":"x","value":"y"}))).await.0, StatusCode::NOT_FOUND);
    let (status, updated) = call_as(&f, &alice, "PUT", &path, Some(json!({"name":"DEPLOY_TOKEN","value":"rotated"}))).await;
    assert_eq!((status, &updated["key_version"]), (StatusCode::OK, &json!(2)));

    // Grants: only to bots the caller manages, explicit and revocable.
    let (_, admins) = call_as(&f, &admin, "POST", "/api/v3/bots", Some(json!({"name":"Admin bot","color":"#000000"}))).await;
    let (_, own) = call_as(&f, &alice, "POST", "/api/v3/bots", Some(json!({"name":"Alice bot","color":"#ffffff"}))).await;
    let grant = |bot: &Value| format!("/api/v3/bots/{}/secrets/grant", bot["id"].as_str().unwrap());
    assert_eq!(call_as(&f, &alice, "PUT", &grant(&admins), Some(json!({"scope":"use"}))).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call_as(&f, &alice, "PUT", &grant(&own), Some(json!({"scope":"everything"}))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(call_as(&f, &alice, "GET", &grant(&own), None).await.1, Value::Null, "nothing is shared by default");
    let (status, granted) = call_as(&f, &alice, "PUT", &grant(&own), Some(json!({"scope":"use"}))).await;
    assert_eq!((status, &granted["scope"]), (StatusCode::OK, &json!("use")));
    assert_eq!(call_as(&f, &alice, "GET", &grant(&own), None).await.1["scope"], "use");
    assert_eq!(call_as(&f, &bob, "GET", &grant(&own), None).await.1, Value::Null, "the grant is alice's vault only");
    let (status, narrowed) = call_as(&f, &alice, "PUT", &grant(&own), Some(json!({"scope":"metadata"}))).await;
    assert_eq!((status, &narrowed["id"]), (StatusCode::OK, &granted["id"]), "one grant per vault and bot");
    assert_eq!(call_as(&f, &alice, "DELETE", &grant(&own), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(call_as(&f, &alice, "GET", &grant(&own), None).await.1, Value::Null);
    assert_eq!(call_as(&f, &alice, "DELETE", &path, None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(call_as(&f, &alice, "DELETE", &path, None).await.0, StatusCode::NOT_FOUND);
    // API keys never reach the vault.
    let (status, key) = call_as(&f, &alice, "POST", "/api/v3/keys", Some(json!({"name":"cli","scope":"control"}))).await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let (status, _, _) = f.call("GET", "/api/v3/secrets", Auth::Key(key["key"].as_str().unwrap()), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn account_skills_are_enabled_per_bot_and_active_only_for_enabled_non_viewers() {
    let x = Exec::new().await;
    let f = &x.f;
    let (alice, bob) = (signed_in(f, "alice@example.com").await, signed_in(f, "bob@example.com").await);
    let bot = x.bot;
    let create = |browser: &Browser, name: &str, body: &str| {
        let (browser, name, body) = (browser.clone(), name.to_owned(), body.to_owned());
        async move { call_as(f, &browser, "POST", "/api/v3/skills", Some(json!({"name":name,"description":format!("{name} things"),"body":body}))).await }
    };
    let toggle = |browser: &Browser, skill: &Value, enabled: bool| {
        let (browser, path) = (browser.clone(), format!("/api/v3/bots/{bot}/skills/{}", skill["id"].as_str().unwrap()));
        async move { call_as(f, &browser, "PUT", &path, Some(json!({"enabled":enabled}))).await.0 }
    };
    let active = || async { call_as(f, &x.admin, "GET", &format!("/api/v3/bots/{bot}/skills"), None).await.1["active"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>() };
    assert_eq!(create(&alice, "Bad_Name", "x").await.0, StatusCode::BAD_REQUEST);
    let (status, deploy) = create(&alice, "deploy", "# Deploy\nRun the pipeline.").await;
    assert_eq!(status, StatusCode::CREATED, "{deploy}");
    assert_eq!(create(&alice, "deploy", "again").await.0, StatusCode::CONFLICT);
    assert_eq!(call_as(f, &bob, "GET", "/api/v3/skills", None).await.1, json!([]), "libraries are owner-only");
    assert_eq!(toggle(&alice, &deploy, true).await, StatusCode::NO_CONTENT);
    assert_eq!(call_as(f, &alice, "GET", "/api/v3/skills", None).await.1[0]["enabled_bot_ids"], json!([bot]));
    assert_eq!(active().await, ["deploy"]);
    // One active name per bot.
    let (_, bobs) = create(&bob, "deploy", "# Bob's deploy").await;
    assert_eq!(toggle(&bob, &bobs, true).await, StatusCode::CONFLICT);
    let path = format!("/api/v3/skills/{}", deploy["id"].as_str().unwrap());
    assert_eq!(call_as(f, &bob, "PATCH", &path, Some(json!({"name":"x","expected_updated_at":deploy["updated_at"]}))).await.0, StatusCode::NOT_FOUND);
    assert_eq!(call_as(f, &alice, "PATCH", &path, Some(json!({"name":"ship","expected_updated_at":"2000-01-01T00:00:00Z"}))).await.0, StatusCode::CONFLICT);
    let (status, renamed) = call_as(f, &alice, "PATCH", &path, Some(json!({"name":"ship","expected_updated_at":deploy["updated_at"]}))).await;
    assert_eq!((status, &renamed["name"]), (StatusCode::OK, &json!("ship")), "{renamed}");
    assert_eq!(toggle(&bob, &bobs, true).await, StatusCode::NO_CONTENT);
    let (_, renamed_back) = call_as(f, &alice, "PATCH", &path, Some(json!({"name":"deploy","expected_updated_at":renamed["updated_at"]}))).await;
    assert_eq!(renamed_back["error"]["code"], "skill_name_conflict", "a rename re-checks every enabled bot");
    // Others may not touch it; admins may only disable it.
    assert_eq!(toggle(&bob, &deploy, false).await, StatusCode::FORBIDDEN);
    assert_eq!(toggle(&x.admin, &deploy, true).await, StatusCode::FORBIDDEN);
    assert_eq!(toggle(&x.admin, &deploy, false).await, StatusCode::NO_CONTENT);
    assert_eq!(active().await, ["deploy"], "only bob's remains");
    assert_eq!(toggle(&alice, &deploy, true).await, StatusCode::NO_CONTENT);

    // The skill tool reads the bot's active skills under the run's fence.
    let session = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    let cancel = CancellationToken::new();
    let skill = |arguments: Value| call(&format!("call_{}", Uuid::new_v4().simple()), "skill", arguments);
    let listed = skills::execute(&runtime, &skill(json!({"op":"list"})), &cancel).await.unwrap();
    let names: Vec<&str> = listed.content["skills"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["deploy", "ship"]);
    assert!(listed.content["repository_errors"][0]["error"].as_str().unwrap().contains("no workspace is bound"));
    let loaded = skills::execute(&runtime, &skill(json!({"op":"load","name":"ship"})), &cancel).await.unwrap();
    assert_eq!((&loaded.content["body"], &loaded.content["source"]), (&json!("# Deploy\nRun the pipeline."), &json!("account")));
    for arguments in [json!({"op":"load","name":"ship","path":"../../etc/passwd"}), json!({"op":"load","name":"../ship"}), json!({"op":"load"}), json!({"op":"delete","name":"ship"}), json!({"op":"list","extra":true})] {
        assert!(skills::execute(&runtime, &skill(arguments.clone()), &cancel).await.unwrap().is_error, "{arguments}");
    }
    let prompt = skills::prompt_block(&x.f.state, &runtime.session).await.unwrap();
    assert!(prompt.contains("- ship: deploy things") && prompt.contains("- deploy: deploy things"), "{prompt}");
    // An owner demoted to viewer (or disabled) no longer contributes active skills.
    sqlx::query("UPDATE users SET role='viewer',version=version+1 WHERE email='alice@example.com'").execute(&x.f.state.db.writer).await.unwrap();
    assert_eq!(active().await, ["deploy"]);
    let unloaded = skills::execute(&runtime, &skill(json!({"op":"load","name":"ship"})), &cancel).await.unwrap();
    assert!(unloaded.is_error && unloaded.content["error"].as_str().unwrap().contains("Unknown or inactive skill"));
    let (_, reader_skill) = create(&alice, "notes", "x").await;
    assert_eq!(toggle(&alice, &reader_skill, true).await, StatusCode::FORBIDDEN, "viewers cannot enable");

    // Invocable skills: active account skills plus the transcript's repository index.
    let listing = ToolResult::success(json!({"op":"list","repo":"app","skills":[
        {"name":"deploy","description":"account","source":"account","hidden":false},
        {"name":"repo/deploy","description":"repo deploy","source":"repository","hidden":false},
        {"name":"lint","description":"repo lint","source":"repository","hidden":true}
    ]}));
    let list_call = call("call_list", "skill", json!({"op":"list"}));
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls = vec![list_call.clone()];
    let mut tool = Message::text("tool", serde_json::to_string(&listing).unwrap());
    tool.tool_call_id = Some(list_call.id.clone());
    for message in [&assistant, &tool] {
        sqlx::query("INSERT INTO messages(session_id,run_id,message,created_at) VALUES($1,$2,$3,$4)")
            .bind(db::id(session)).bind(db::id(run)).bind(serde_json::to_value(message).unwrap()).bind(db::ts(db::now()))
            .execute(&x.f.state.db.writer).await.unwrap();
    }
    let (status, available) = call_as(f, &bob, "GET", &format!("/api/v3/bots/{bot}/sessions/{session}/skills"), None).await;
    assert_eq!(status, StatusCode::OK, "{available}");
    let names: Vec<&str> = available.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["deploy", "repo/deploy", "lint"]);
    assert_eq!(call_as(f, &bob, "GET", &format!("/api/v3/bots/{}/sessions/{session}/skills", Uuid::new_v4()), None).await.0, StatusCode::NOT_FOUND);
    let mut connection = x.f.state.db.reader.acquire().await.unwrap();
    for (name, known) in [("deploy", true), ("repo/deploy", true), ("lint", true), ("ship", false), ("missing", false), ("Bad", false)] {
        assert_eq!(skills::validate_invocation(&mut connection, bot, session, name).await.is_ok(), known, "{name}");
    }
}
