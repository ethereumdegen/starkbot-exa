//! Instance-level resources on SQLite (ported from the Postgres suite): eval runs are
//! written only by their credential (or an admin), read by everyone, abandoned when
//! their harness goes silent and bounded at 4 MiB; the model catalog is secret-free and
//! follows the live connections without becoming a funding fallback; account skills are
//! browser-written and validated, and a bot's active skills follow their owners'
//! authority through disable, re-enable, downgrade and promotion.
use crate::{
    api_tests::id,
    auth_tests::{Auth, Browser},
    db,
    evals::MAX_RESULTS,
    exec_tests::Exec,
    integrations,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

fn results(suite: &str, cases: usize) -> Value {
    json!({
        "suite": suite,
        "target": {"url": "https://starkbot.example", "bot_id": Uuid::nil()},
        "totals": {"cases": cases, "passed": 0, "failed": 0},
        "cases": (0..cases).map(|i| json!({"id": format!("case-{i}"), "passed": null, "attempts": []})).collect::<Vec<_>>(),
    })
}
fn evals(x: &Exec) -> String {
    format!("/api/v3/bots/{}/evals", x.bot)
}
/// A control-scoped API key of a signed-in user.
async fn control_key(x: &Exec, browser: &Browser) -> String {
    let created = x.ok("POST", "/api/v3/keys", Auth::Browser(browser), Some(json!({"name":"harness","scope":"control"})), StatusCode::OK).await;
    created["key"].as_str().unwrap().to_owned()
}
async fn create_eval(x: &Exec, key: &str, suite: &str) -> String {
    let created = x.ok("POST", &evals(x), Auth::Key(key), Some(json!({"suite":suite,"status":"running","results":results(suite, 1)})), StatusCode::CREATED).await;
    created["id"].as_str().unwrap().to_owned()
}
/// Moves an eval run's last contact `minutes` into the past.
async fn last_heard(x: &Exec, run: &str, minutes: i64) {
    x.exec("UPDATE eval_runs SET updated_at=$2 WHERE id=$1", &[run, &db::ts(db::now() - chrono::Duration::minutes(minutes))]).await;
}
async fn change_member(x: &Exec, user: Uuid, change: Value) {
    x.ok("PATCH", &format!("/api/v3/members/{user}"), Auth::Browser(&x.admin), Some(change), StatusCode::OK).await;
}

#[tokio::test]
async fn eval_runs_are_written_by_their_credential_or_an_admin_and_read_by_everyone() {
    let x = Exec::new().await;
    let (member_browser, member) = x.member("harness@example.com").await;
    let (key, second_key) = (control_key(&x, &member_browser).await, control_key(&x, &member_browser).await);
    let viewer = x.viewer().await;
    let read_key = x.key("read").await;
    let created = x.ok("POST", &evals(&x), Auth::Key(&key), Some(json!({"suite":"smoke","status":"running","results":results("smoke", 2)})), StatusCode::CREATED).await;
    assert_eq!((&created["status"], &created["totals"]["cases"]), (&json!("running"), &json!(2)));
    let path = format!("{}/{}", evals(&x), created["id"].as_str().unwrap());

    for reader in [Auth::Browser(&viewer), Auth::Key(&read_key)] {
        let list = x.ok("GET", &evals(&x), reader, None, StatusCode::OK).await;
        assert_eq!((&list[0]["id"], &list[0]["suite"]), (&created["id"], &json!("smoke")));
        assert!(list[0].get("results").is_none(), "summaries omit the document");
        let run = x.ok("GET", &path, reader, None, StatusCode::OK).await;
        assert_eq!((&run["results"]["cases"][1]["id"], &run["created_by"]), (&json!("case-1"), &json!(member.user_id)));
        assert_eq!(x.api("POST", &evals(&x), reader, Some(json!({"suite":"x","status":"running","results":results("x", 1)}))).await.0, StatusCode::FORBIDDEN);
        assert_eq!(x.api("PUT", &path, reader, Some(json!({"status":"passed","results":results("smoke", 2)}))).await.0, StatusCode::FORBIDDEN);
    }
    // Only the creating credential or an admin updates it: not another member, nor the
    // creator's other key.
    let (other_browser, _) = x.member("other@example.com").await;
    let other_key = control_key(&x, &other_browser).await;
    for key in [&other_key, &second_key] {
        assert_eq!(x.api("PUT", &path, Auth::Key(key), Some(json!({"status":"failed","results":results("smoke", 2)}))).await.0, StatusCode::FORBIDDEN);
    }
    let mut partial = results("smoke", 2);
    partial["cases"][0]["attempts"] = json!([{"attempt":1,"session_id":Uuid::new_v4()}]);
    x.ok("PUT", &path, Auth::Key(&key), Some(json!({"status":"running","results":partial})), StatusCode::OK).await;
    let passed = x.ok("PUT", &path, Auth::Browser(&x.admin), Some(json!({"status":"passed","results":results("smoke", 2)})), StatusCode::OK).await;
    assert_eq!(passed["status"], "passed");
    // Finished runs are immutable, even for their creator.
    assert_eq!(x.api("PUT", &path, Auth::Key(&key), Some(json!({"status":"running","results":results("smoke", 2)}))).await.0, StatusCode::CONFLICT);
    assert_eq!(x.ok("GET", &path, Auth::Key(&key), None, StatusCode::OK).await["status"], "passed");

    for body in [
        json!({"suite":"x","status":"running","results":{"cases":[]}}),
        json!({"suite":"x","status":"running","results":{"totals":{},"cases":{}}}),
        json!({"suite":"x","status":"done","results":results("x", 1)}),
        json!({"suite":"x","status":"abandoned","results":results("x", 1)}),
        json!({"suite":"","status":"running","results":results("x", 1)}),
        json!({"suite":"x".repeat(201),"status":"running","results":results("x", 1)}),
    ] {
        assert_eq!(x.api("POST", &evals(&x), Auth::Key(&key), Some(body.clone())).await.0, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(x.api("GET", &format!("{}/{}", evals(&x), Uuid::nil()), Auth::Key(&key), None).await.0, StatusCode::NOT_FOUND);
    // A run belongs to its bot: another bot's path does not reach it.
    let other_bot = Uuid::new_v4();
    x.exec("INSERT INTO bots(id,name,color,created_at,updated_at) VALUES($1,'Other','#000000',$2,$2)", &[&other_bot.to_string(), &db::ts(db::now())]).await;
    let foreign = format!("/api/v3/bots/{other_bot}/evals");
    assert_eq!(x.ok("GET", &foreign, Auth::Key(&key), None, StatusCode::OK).await, json!([]));
    let foreign_run = format!("{foreign}/{}", created["id"].as_str().unwrap());
    assert_eq!(x.api("GET", &foreign_run, Auth::Key(&key), None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(x.api("PUT", &foreign_run, Auth::Browser(&x.admin), Some(json!({"status":"failed","results":results("smoke", 2)}))).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn silent_eval_runs_are_abandoned_after_ten_minutes_and_refuse_late_updates() {
    let x = Exec::new().await;
    let (member_browser, _) = x.member("harness@example.com").await;
    let key = control_key(&x, &member_browser).await;
    let viewer = x.viewer().await;
    let mut ids = std::collections::HashMap::new();
    for suite in ["silent", "quiet", "beating", "unread", "finished"] {
        ids.insert(suite, create_eval(&x, &key, suite).await);
    }
    let path = |suite: &str| format!("{}/{}", evals(&x), ids[suite]);
    let mut errored = results("finished", 1);
    errored["error"] = json!("harness interrupted by SIGTERM");
    let finished = x.ok("PUT", &path("finished"), Auth::Key(&key), Some(json!({"status":"error","results":errored})), StatusCode::OK).await;
    assert_eq!(finished["reason"], "harness interrupted by SIGTERM", "error runs carry the harness's reason");
    for suite in ["silent", "finished"] {
        last_heard(&x, &ids[suite], 11).await;
    }
    last_heard(&x, &ids["quiet"], 9).await;
    // A heartbeat restarts the clock: created 18 minutes ago, heard from 9 minutes ago.
    x.exec("UPDATE eval_runs SET created_at=$2 WHERE id=$1", &[&ids["beating"], &db::ts(db::now() - chrono::Duration::minutes(18))]).await;
    last_heard(&x, &ids["beating"], 9).await;
    let stale = x.value("SELECT updated_at FROM eval_runs WHERE id=$1", ids["beating"].parse().unwrap()).await;
    x.ok("PUT", &path("beating"), Auth::Key(&key), Some(json!({"status":"running","results":results("beating", 1)})), StatusCode::OK).await;
    assert_ne!(x.value("SELECT updated_at FROM eval_runs WHERE id=$1", ids["beating"].parse().unwrap()).await, stale, "an upload is a heartbeat");
    last_heard(&x, &ids["beating"], 9).await;
    let silent_heard = x.value("SELECT updated_at FROM eval_runs WHERE id=$1", ids["silent"].parse().unwrap()).await;

    // Any reader, even a viewer, sees the derived final status.
    let list = x.ok("GET", &evals(&x), Auth::Browser(&viewer), None, StatusCode::OK).await;
    let listed = |suite: &str| list.as_array().unwrap().iter().find(|run| run["id"] == ids[suite].as_str()).cloned().unwrap();
    assert_eq!(listed("silent")["status"], "abandoned");
    assert!(listed("silent")["reason"].as_str().unwrap().contains("no upload or heartbeat for 10 minutes"), "{}", listed("silent"));
    for suite in ["quiet", "beating", "unread"] {
        assert_eq!((&listed(suite)["status"], &listed(suite)["reason"]), (&json!("running"), &Value::Null), "{suite}");
    }
    assert_eq!(listed("finished")["status"], "error", "finished runs are never abandoned");
    let run = x.ok("GET", &path("silent"), Auth::Browser(&viewer), None, StatusCode::OK).await;
    assert_eq!((&run["status"], &run["reason"]), (&json!("abandoned"), &listed("silent")["reason"]));
    assert_eq!(run["results"]["cases"][0]["id"], "case-0", "the last upload stays readable");
    let reported: chrono::DateTime<chrono::Utc> = serde_json::from_value(run["updated_at"].clone()).unwrap();
    let heard: chrono::DateTime<chrono::Utc> = silent_heard.as_str().unwrap().parse().unwrap();
    assert_eq!(reported, heard, "updated_at stays the harness's last contact");
    assert_eq!(x.value("SELECT status FROM eval_runs WHERE id=$1", ids["silent"].parse().unwrap()).await, "abandoned", "the mark is persisted");

    // A harness that comes back late is refused, whether or not anyone looked first.
    last_heard(&x, &ids["unread"], 11).await;
    for suite in ["silent", "unread"] {
        for status in ["running", "passed"] {
            let (code, body) = x.api("PUT", &path(suite), Auth::Key(&key), Some(json!({"status":status,"results":results(suite, 1)}))).await;
            assert!(code == StatusCode::CONFLICT && body.to_string().contains("abandoned"), "{suite} {status}: {code} {body}");
        }
        assert_eq!(x.ok("GET", &path(suite), Auth::Key(&key), None, StatusCode::OK).await["status"], "abandoned", "{suite}");
    }
}

#[tokio::test]
async fn eval_results_are_limited_to_four_mebibytes_by_the_api_and_the_table() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let mut oversized = results("large", 1);
    oversized["cases"][0]["reference"] = json!("r".repeat(MAX_RESULTS));
    assert_eq!(x.api("POST", &evals(&x), admin, Some(json!({"suite":"large","status":"running","results":oversized.clone()}))).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(x.f.count("SELECT count(*) FROM eval_runs").await, 0);
    let direct = sqlx::query("INSERT INTO eval_runs(id,bot_id,suite,status,results,created_at,updated_at) VALUES($1,$2,'x','running',$3,$4,$4)")
        .bind(db::id(Uuid::new_v4())).bind(db::id(x.bot)).bind(&oversized).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await;
    assert!(direct.is_err(), "the table enforces the limit regardless of the API");
}

#[tokio::test]
async fn the_model_catalog_is_secret_free_follows_live_connections_and_funds_nothing() {
    let x = Exec::new().await;
    let viewer = x.viewer().await;
    let read_key = x.key("read").await;
    let mut expected = json!({
        "default_provider":"openai",
        "default_model":"gpt-6-luna",
        "providers":[
            {"id":"chatgpt","name":"ChatGPT plan","configured":false,"models":[],
                "notice":"Not connected: an admin can use Continue with ChatGPT in Admin → Connections."},
            {"id":"openai","name":"OpenAI","configured":true,"models":[
                {"id":"gpt-6-luna","name":"GPT-6 Luna"},{"id":"gpt-6.2-sol","name":"GPT-6.2 Sol"},{"id":"gpt-6.2-astra","name":"GPT-6.2 Astra"}]},
            {"id":"anthropic","name":"Anthropic","configured":false,"models":[
                {"id":"claude-sonnet-5-5","name":"Claude Sonnet 5.5"},{"id":"claude-opus-5-5","name":"Claude Opus 5.5"},{"id":"claude-haiku-5-5","name":"Claude Haiku 5.5"}]}
        ]
    });
    for reader in [Auth::Browser(&viewer), Auth::Key(&read_key)] {
        assert_eq!(x.ok("GET", "/api/v3/models", reader, None, StatusCode::OK).await, expected, "only curated public model metadata");
    }
    assert_eq!(x.api("GET", "/api/v3/models", Auth::None, None).await.0, StatusCode::UNAUTHORIZED);
    // A connection marks its provider configured and reveals nothing about itself.
    let connection = Uuid::new_v4();
    let secret = "sk-ant-test_catalog_credential_1234567890";
    let ciphertext = integrations::encrypt_secret(&x.f.state, connection, "anthropic", secret).unwrap();
    sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_by,created_at) VALUES($1,'anthropic','Private connection',$2,$3,$4,$5)")
        .bind(db::id(connection)).bind(&ciphertext).bind(json!({"private_marker":"not_catalog_metadata"})).bind(db::id(x.principal.user_id)).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    expected["providers"][2]["configured"] = json!(true);
    let catalog = x.ok("GET", "/api/v3/models", Auth::Browser(&viewer), None, StatusCode::OK).await;
    assert_eq!(catalog, expected);
    for private in [secret, ciphertext.as_str(), "Private connection", "not_catalog_metadata"] {
        assert!(!catalog.to_string().contains(private));
    }
    // Revoking the OpenAI connection unconfigures it, and nothing else funds its runs.
    x.ok("DELETE", &format!("/api/v3/integrations/{}", x.provider), Auth::Browser(&x.admin), None, StatusCode::NO_CONTENT).await;
    expected["providers"][1]["configured"] = json!(false);
    assert_eq!(x.ok("GET", "/api/v3/models", Auth::Key(&read_key), None, StatusCode::OK).await, expected);
    let session = x.ok("POST", &format!("/api/v3/bots/{}/sessions", x.bot), Auth::Browser(&x.admin), Some(json!({})), StatusCode::CREATED).await;
    let (status, body) = x.api("POST", &format!("/api/v3/bots/{}/sessions/{}/messages", x.bot, id(&session, "id")), Auth::Browser(&x.admin), Some(json!({"message":"no connection funds this"}))).await;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("precondition_failed")), "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("provider connection is missing"), "{body}");
    assert_eq!(x.f.count("SELECT count(*) FROM runs").await, 0);
}

#[tokio::test]
async fn account_skills_are_browser_written_validated_and_owner_managed() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let key = x.key("admin").await;
    assert_eq!(x.api("POST", "/api/v3/skills", Auth::Key(&key), Some(json!({"name":"keyed","description":"d","body":"b"}))).await.0, StatusCode::FORBIDDEN, "skills are browser-written");
    for invalid in [
        json!({"name":"-lead","description":"d","body":"b"}),
        json!({"name":"ok","description":"","body":"b"}),
        json!({"name":"ok","description":"x".repeat(1025),"body":"b"}),
        json!({"name":"ok","description":"d","body":"x".repeat(65_537)}),
    ] {
        assert_eq!(x.api("POST", "/api/v3/skills", admin, Some(invalid.clone())).await.0, StatusCode::BAD_REQUEST, "{invalid}");
    }
    let skill = x.ok("POST", "/api/v3/skills", admin, Some(json!({"name":"deploy","description":"d","body":"# Deploy"})), StatusCode::CREATED).await;
    assert_eq!(skill["enabled_bot_ids"], json!([]));
    let path = format!("/api/v3/skills/{}", skill["id"].as_str().unwrap());
    let updated = x.ok("PATCH", &path, admin, Some(json!({"body":"# Deploy v2","hidden":true,"expected_updated_at":skill["updated_at"]})), StatusCode::OK).await;
    assert_eq!((&updated["body"], &updated["hidden"]), (&json!("# Deploy v2"), &json!(true)));
    assert_eq!(x.api("PATCH", &path, admin, Some(json!({"body":"stale","expected_updated_at":skill["updated_at"]}))).await.0, StatusCode::CONFLICT);
    x.ok("DELETE", &path, admin, None, StatusCode::NO_CONTENT).await;
    assert_eq!(x.ok("GET", "/api/v3/skills", admin, None, StatusCode::OK).await, json!([]));
    assert_eq!(x.api("DELETE", &path, admin, None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_bots_active_skills_follow_their_owners_authority() {
    let x = &Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let (alice_browser, alice) = x.member("alice@example.com").await;
    let alice_auth = Auth::Browser(&alice_browser);
    x.exec("UPDATE users SET display_name='Mia Member' WHERE id=$1", &[&alice.user_id.to_string()]).await;
    let viewer = x.viewer().await;
    let bot_skills = format!("/api/v3/bots/{}/skills", x.bot);
    let create = |auth, name: &'static str| async move {
        x.ok("POST", "/api/v3/skills", auth, Some(json!({"name":name,"description":format!("{name} description"),"body":format!("{name} body")})), StatusCode::CREATED).await
    };
    let toggle = |auth, skill: Value, enabled: bool| {
        let path = format!("{bot_skills}/{}", skill["id"].as_str().unwrap());
        async move { x.api("PUT", &path, auth, Some(json!({"enabled":enabled}))).await }
    };
    let active = || async {
        let view = x.ok("GET", &bot_skills, admin, None, StatusCode::OK).await;
        view["active"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let review = create(alice_auth, "review").await;
    assert_eq!(toggle(alice_auth, review.clone(), true).await.0, StatusCode::NO_CONTENT);
    let admin_skill = create(admin, "admin-skill").await;
    assert_eq!(toggle(admin, admin_skill, true).await.0, StatusCode::NO_CONTENT);
    assert_eq!(active().await, ["review", "admin-skill"]);

    // The view tells each caller what it may do.
    let view = x.ok("GET", &bot_skills, Auth::Browser(&viewer), None, StatusCode::OK).await;
    assert_eq!((&view["can_enable"], &view["can_disable_others"], &view["mine"]), (&json!(false), &json!(false), &json!([])));
    let listed = view["active"].as_array().unwrap().iter().find(|s| s["name"] == "review").unwrap();
    assert_eq!((&listed["owner_name"], &listed["body"]), (&json!("Mia Member"), &json!("review body")));
    let view = x.ok("GET", &bot_skills, alice_auth, None, StatusCode::OK).await;
    assert_eq!((&view["can_enable"], &view["can_disable_others"]), (&json!(true), &json!(false)));
    assert_eq!(x.ok("GET", &bot_skills, admin, None, StatusCode::OK).await["can_disable_others"], true);
    // A clashing name names the active skill's owner.
    let clash = create(admin, "review").await;
    let (status, error) = toggle(admin, clash, true).await;
    assert_eq!((status, &error["error"]["code"]), (StatusCode::CONFLICT, &json!("skill_name_conflict")));
    assert!(error["error"]["message"].as_str().unwrap().contains("Mia Member"), "{error}");

    // Disabled, the owner's skill leaves the bot; re-enabled, it returns. Downgraded to
    // viewer it leaves again; promoted back to member it returns.
    change_member(x, alice.user_id, json!({"disabled":true})).await;
    assert_eq!(active().await, ["admin-skill"]);
    change_member(x, alice.user_id, json!({"disabled":false})).await;
    assert_eq!(active().await, ["review", "admin-skill"]);
    change_member(x, alice.user_id, json!({"role":"viewer"})).await;
    assert_eq!(active().await, ["admin-skill"]);
    change_member(x, alice.user_id, json!({"role":"member"})).await;
    assert_eq!(active().await, ["review", "admin-skill"]);
}
