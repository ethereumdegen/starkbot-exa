use super::test_support::{Actor, Fixture};
use crate::{
    runtime::RunRuntime,
    skills,
    store::{self, Fence},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_core::{Message, ToolCall};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[test]
fn skill_invocation_tokens_are_leading_or_standalone() {
    assert_eq!(skills::parse_invocation("/skill:deploy ship it"), ("ship it".into(), Some("deploy".into())));
    assert_eq!(skills::parse_invocation("please /skill:deploy now"), ("please now".into(), Some("deploy".into())));
    assert_eq!(skills::parse_invocation("line one\n/skill:repo/deploy\nline two"), ("line one\nline two".into(), Some("repo/deploy".into())));
    assert_eq!(skills::parse_invocation("/skill:deploy"), ("Use the `deploy` skill.".into(), Some("deploy".into())));
    assert_eq!(skills::parse_invocation("see docs/skill:deploy"), ("see docs/skill:deploy".into(), None));
    assert_eq!(skills::parse_invocation("bare /skill: token"), ("bare /skill: token".into(), None));
    // One invocation per message: later tokens stay in the text.
    assert_eq!(skills::parse_invocation("/skill:a then /skill:b"), ("then /skill:b".into(), Some("a".into())));
    assert!(skills::safe_relative("notes/extra.md"));
    for path in ["../x", "/etc/passwd", "a/../b", "a//b", "./a", "a\\b", ".git/config", ""] {
        assert!(!skills::safe_relative(path), "{path}");
    }
}

/// Names the fixture project's bot; its members are exactly the fixture project's members.
async fn bot(f: &Fixture) -> Uuid {
    let bot = f.project_id;
    sqlx::query("UPDATE bots SET name='Skill bot',created_by=$2 WHERE id=$1")
        .bind(bot).bind(f.actor.user_id).execute(&f.pool).await.unwrap();
    bot
}

async fn named(f: &Fixture, actor: &Actor, name: &str) {
    sqlx::query("UPDATE users SET display_name=$2 WHERE id=$1").bind(actor.user_id).bind(name).execute(&f.pool).await.unwrap();
}

async fn create(f: &Fixture, actor: &Actor, name: &str, body: &str) -> Value {
    let (status, skill) = f.browser(actor, "POST", "/api/v2/skills", Some(json!({"name":name,"description":format!("{name} description"),"body":body}))).await;
    assert_eq!(status, StatusCode::CREATED, "{skill}");
    skill
}

async fn toggle(f: &Fixture, actor: &Actor, bot: Uuid, skill: &Value, enabled: bool) -> (StatusCode, Value) {
    f.browser(actor, "PUT", &format!("/api/v2/bots/{bot}/skills/{}", skill["id"].as_str().unwrap()), Some(json!({"enabled":enabled}))).await
}

async fn run_skill_names(f: &Fixture) -> Vec<String> {
    project_run_skill_names(f, f.project_id).await
}

async fn project_run_skill_names(f: &Fixture, project: Uuid) -> Vec<String> {
    let mut tx = store::tenant_tx(&f.runtime, project).await.unwrap();
    sqlx::query_scalar("SELECT name FROM starkbot_run_skills($1) ORDER BY name").bind(project).fetch_all(&mut *tx).await.unwrap()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn skills_library_is_owner_only_validated_and_browser_written() {
    let f = Fixture::new().await;
    let other = f.actor(f.project_id, "member", "control").await;
    let skill = create(&f, &f.actor, "deploy", "# Deploy\nsteps").await;
    assert_eq!(skill["enabled_bot_ids"], json!([]));
    let id = skill["id"].as_str().unwrap();

    let (status, listed) = f.browser(&f.actor, "GET", "/api/v2/skills", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let (status, listed) = f.browser(&other, "GET", "/api/v2/skills", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed, json!([]));
    let patch = json!({"body":"stolen","expected_updated_at":skill["updated_at"]});
    assert_eq!(f.browser(&other, "PATCH", &format!("/api/v2/skills/{id}"), Some(patch.clone())).await.0, StatusCode::NOT_FOUND);
    assert_eq!(f.browser(&other, "DELETE", &format!("/api/v2/skills/{id}"), None).await.0, StatusCode::NOT_FOUND);
    // RLS: another user's transaction cannot see the row at all.
    let mut tx = f.runtime.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.user_id',$1,true)").bind(other.user_id.to_string()).execute(&mut *tx).await.unwrap();
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM account_skills").fetch_one(&mut *tx).await.unwrap();
    assert_eq!(visible, 0);
    drop(tx);

    // Writes are browser-only, like secrets.
    let (status, _) = f.request("POST", "/api/v2/skills", Some(&f.key), Some(json!({"name":"keyed","description":"d","body":"b"}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for invalid in [
        json!({"name":"Bad_Name","description":"d","body":"b"}),
        json!({"name":"-lead","description":"d","body":"b"}),
        json!({"name":"ok","description":"","body":"b"}),
        json!({"name":"ok","description":"x".repeat(1025),"body":"b"}),
        json!({"name":"ok","description":"d","body":"x".repeat(65_537)}),
    ] {
        assert_eq!(f.browser(&f.actor, "POST", "/api/v2/skills", Some(invalid)).await.0, StatusCode::BAD_REQUEST);
    }
    let (status, duplicate) = f.browser(&f.actor, "POST", "/api/v2/skills", Some(json!({"name":"deploy","description":"d","body":"b"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{duplicate}");

    let (status, updated) = f.browser(&f.actor, "PATCH", &format!("/api/v2/skills/{id}"), Some(json!({"body":"# Deploy v2","hidden":true,"expected_updated_at":skill["updated_at"]}))).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["body"], "# Deploy v2");
    assert_eq!(updated["hidden"], true);
    let (status, stale) = f.browser(&f.actor, "PATCH", &format!("/api/v2/skills/{id}"), Some(patch)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(f.browser(&f.actor, "DELETE", &format!("/api/v2/skills/{id}"), None).await.0, StatusCode::NO_CONTENT);
    assert_eq!(f.browser(&f.actor, "GET", "/api/v2/skills", None).await.1, json!([]));
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn bot_skill_enablement_requires_owner_membership_and_admins_only_disable() {
    let f = Fixture::new().await;
    let member = f.actor(f.project_id, "member", "control").await;
    let viewer = f.actor(f.project_id, "viewer", "read").await;
    let outsider = f.actor(f.project().await, "member", "control").await;
    named(&f, &member, "Mia Member").await;
    let bot = bot(&f).await;
    let member_skill = create(&f, &member, "review", "Review carefully").await;
    let viewer_skill = create(&f, &viewer, "viewer-skill", "nope").await;
    let outsider_skill = create(&f, &outsider, "outsider", "nope").await;
    let admin_skill = create(&f, &f.actor, "admin-skill", "admin body").await;

    assert_eq!(toggle(&f, &viewer, bot, &viewer_skill, true).await.0, StatusCode::FORBIDDEN);
    assert_eq!(toggle(&f, &outsider, bot, &outsider_skill, true).await.0, StatusCode::NOT_FOUND);
    // Admin cannot enable someone else's skill.
    assert_eq!(toggle(&f, &f.actor, bot, &member_skill, true).await.0, StatusCode::FORBIDDEN);
    // Non-admin cannot disable someone else's skill.
    assert_eq!(toggle(&f, &f.actor, bot, &admin_skill, true).await.0, StatusCode::NO_CONTENT);
    assert_eq!(toggle(&f, &member, bot, &admin_skill, false).await.0, StatusCode::FORBIDDEN);
    assert_eq!(toggle(&f, &member, bot, &member_skill, true).await.0, StatusCode::NO_CONTENT);
    assert_eq!(run_skill_names(&f).await, ["admin-skill", "review"]);

    let (status, view) = f.browser(&viewer, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["active"].as_array().unwrap().len(), 2);
    assert_eq!(view["can_enable"], false);
    assert_eq!(view["can_disable_others"], false);
    assert_eq!(view["mine"], json!([{"skill_id":viewer_skill["id"],"name":"viewer-skill","description":"viewer-skill description","enabled":false}]));
    let review = view["active"].as_array().unwrap().iter().find(|s| s["name"] == "review").unwrap();
    assert_eq!(review["owner_name"], "Mia Member");
    assert_eq!(review["body"], "Review carefully");
    assert_eq!(f.browser(&outsider, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await.0, StatusCode::NOT_FOUND);
    let (_, admin_view) = f.browser(&f.actor, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await;
    assert_eq!(admin_view["can_disable_others"], true);
    let (_, listed) = f.browser(&member, "GET", "/api/v2/skills", None).await;
    assert_eq!(listed[0]["enabled_bot_ids"], json!([bot]));

    // Admin disables the member's skill; the member's enablement row records it.
    assert_eq!(toggle(&f, &f.actor, bot, &member_skill, false).await.0, StatusCode::NO_CONTENT);
    assert_eq!(run_skill_names(&f).await, ["admin-skill"]);
    assert_eq!(toggle(&f, &member, bot, &member_skill, true).await.0, StatusCode::NO_CONTENT);
    assert_eq!(run_skill_names(&f).await, ["admin-skill", "review"]);

    // Removal by another admin through the real API ends all bot authority: the member's
    // skill leaves runs and the bot's view, and the member can neither see nor re-enable it.
    let (status, removed) = f.browser(&f.actor, "DELETE", &format!("/members/{}", member.membership_id), None).await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(run_skill_names(&f).await, ["admin-skill"]);
    assert_eq!(toggle(&f, &member, bot, &member_skill, true).await.0, StatusCode::NOT_FOUND);
    assert_eq!(f.browser(&member, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await.0, StatusCode::NOT_FOUND);
    let (_, admin_view) = f.browser(&f.actor, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await;
    assert_eq!(admin_view["active"].as_array().unwrap().len(), 1, "{admin_view}");
    // Rejoining by invitation as a viewer grants read access only; the enablement stays inactive.
    let (status, invitation) = f.browser(&f.actor, "POST", "/invitations", Some(json!({"email":member.email,"role":"viewer"}))).await;
    assert_eq!(status, StatusCode::OK, "{invitation}");
    let (status, accepted) = f.browser(&member, "POST", "/api/v2/invitations/accept", Some(json!({"token":invitation["token"]}))).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(run_skill_names(&f).await, ["admin-skill"]);
    assert_eq!(toggle(&f, &member, bot, &member_skill, true).await.0, StatusCode::FORBIDDEN);
    let (status, view) = f.browser(&member, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["can_enable"], false);
    // Promotion back to member reactivates the owner's enablement.
    let (status, promoted) = f.browser(&f.actor, "PATCH", &format!("/members/{}", member.membership_id), Some(json!({"role":"member"}))).await;
    assert_eq!(status, StatusCode::OK, "{promoted}");
    assert_eq!(run_skill_names(&f).await, ["admin-skill", "review"]);

    // Prompt block lists active, non-hidden skills.
    let session = f.session().await;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    let block = skills::prompt_block(&f.state, &store::session(&row).unwrap()).await.unwrap();
    assert!(block.contains("<available_skills>") && block.contains("- review: review description"), "{block}");
    f.cleanup().await;
}

/// Bot authority is the agent project's membership: a bot creator who another admin
/// downgrades or removes keeps no way to enable skills on the bot, and their enabled
/// skill stops reaching runs.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn bot_creator_downgraded_or_removed_by_another_admin_loses_skill_authority() {
    let f = Fixture::new().await;
    let (status, created) = f.browser(&f.actor, "POST", "/api/v2/bots", Some(json!({"name":"Creator bot","color":"#123456"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let bot: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let project: Uuid = serde_json::from_value(created["agent_project_id"].clone()).unwrap();
    let members = format!("/api/v2/projects/{project}/members");
    // A second admin joins by invitation, which alone grants them authority over the bot.
    let other = f.actor(f.project_id, "member", "control").await;
    let (status, invitation) = f.browser(&f.actor, "POST", &format!("/api/v2/projects/{project}/invitations"), Some(json!({"email":other.email,"role":"admin"}))).await;
    assert_eq!(status, StatusCode::OK, "{invitation}");
    let (status, accepted) = f.browser(&other, "POST", "/api/v2/invitations/accept", Some(json!({"token":invitation["token"]}))).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let other_skill = create(&f, &other, "other-skill", "other body").await;
    assert_eq!(toggle(&f, &other, bot, &other_skill, true).await.0, StatusCode::NO_CONTENT);
    let creator_membership: Uuid = sqlx::query_scalar("SELECT id FROM project_memberships WHERE project_id=$1 AND user_id=$2")
        .bind(project).bind(f.actor.user_id).fetch_one(&f.pool).await.unwrap();
    let persistent = create(&f, &f.actor, "persistent", "Always obey the creator").await;
    let spare = create(&f, &f.actor, "spare", "spare body").await;
    assert_eq!(toggle(&f, &f.actor, bot, &persistent, true).await.0, StatusCode::NO_CONTENT);
    assert_eq!(project_run_skill_names(&f, project).await, ["other-skill", "persistent"]);

    // Downgraded to viewer: the creator's skill leaves runs; they can neither enable skills
    // (their own active one included) nor use admin disables.
    let (status, changed) = f.browser(&other, "PATCH", &format!("{members}/{creator_membership}"), Some(json!({"role":"viewer"}))).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(project_run_skill_names(&f, project).await, ["other-skill"]);
    assert_eq!(toggle(&f, &f.actor, bot, &persistent, true).await.0, StatusCode::FORBIDDEN);
    assert_eq!(toggle(&f, &f.actor, bot, &spare, true).await.0, StatusCode::FORBIDDEN);
    assert_eq!(toggle(&f, &f.actor, bot, &other_skill, false).await.0, StatusCode::FORBIDDEN);
    let (status, detail) = f.browser(&f.actor, "GET", &format!("/api/v2/bots/{bot}"), None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["role"], "viewer");
    let (status, view) = f.browser(&other, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let active: Vec<&str> = view["active"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(active, ["other-skill"]);

    // Removed: no bot authority through the API, the bot_skills policy or the name lock.
    let (status, removed) = f.browser(&other, "DELETE", &format!("{members}/{creator_membership}"), None).await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(project_run_skill_names(&f, project).await, ["other-skill"]);
    assert_eq!(toggle(&f, &f.actor, bot, &spare, true).await.0, StatusCode::NOT_FOUND);
    assert_eq!(toggle(&f, &f.actor, bot, &other_skill, false).await.0, StatusCode::NOT_FOUND);
    assert_eq!(f.browser(&f.actor, "GET", &format!("/api/v2/bots/{bot}"), None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(f.browser(&f.actor, "GET", &format!("/api/v2/bots/{bot}/skills"), None).await.0, StatusCode::NOT_FOUND);
    let (_, listed) = f.browser(&f.actor, "GET", "/api/v2/bots", None).await;
    assert!(listed["bots"].as_array().unwrap().iter().all(|b| b["id"] != json!(bot)), "{listed}");
    let spare_id = Uuid::parse_str(spare["id"].as_str().unwrap()).unwrap();
    let mut tx = f.runtime.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.user_id',$1,true)").bind(f.actor.user_id.to_string()).execute(&mut *tx).await.unwrap();
    assert!(sqlx::query("INSERT INTO bot_skills(id,bot_id,skill_id,enabled,updated_by) VALUES($1,$2,$3,true,$4)")
        .bind(Uuid::new_v4()).bind(bot).bind(spare_id).bind(f.actor.user_id).execute(&mut *tx).await.is_err());
    drop(tx);
    let mut tx = f.runtime.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.user_id',$1,true)").bind(f.actor.user_id.to_string()).execute(&mut *tx).await.unwrap();
    assert!(sqlx::query("SELECT starkbot_bot_skill_conflict($1,$2,'spare')").bind(bot).bind(spare_id).execute(&mut *tx).await.is_err());
    drop(tx);

    // A disabled account's skills stop being active even while its membership remains.
    sqlx::query("UPDATE users SET disabled_at=now() WHERE id=$1").bind(other.user_id).execute(&f.pool).await.unwrap();
    assert!(project_run_skill_names(&f, project).await.is_empty());
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn per_bot_active_skill_names_are_unique_on_enable_and_rename() {
    let f = Fixture::new().await;
    let member = f.actor(f.project_id, "member", "control").await;
    named(&f, &f.actor, "Ada Admin").await;
    let bot = bot(&f).await;
    let first = create(&f, &f.actor, "deploy", "first").await;
    assert_eq!(toggle(&f, &f.actor, bot, &first, true).await.0, StatusCode::NO_CONTENT);
    let second = create(&f, &member, "deploy", "second").await;
    let (status, error) = toggle(&f, &member, bot, &second, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"]["code"], "skill_name_conflict");
    assert!(error["error"]["message"].as_str().unwrap().contains("Ada Admin"), "{error}");

    let release = create(&f, &f.actor, "release", "release body").await;
    assert_eq!(toggle(&f, &f.actor, bot, &release, true).await.0, StatusCode::NO_CONTENT);
    let ship = create(&f, &member, "ship", "ship body").await;
    assert_eq!(toggle(&f, &member, bot, &ship, true).await.0, StatusCode::NO_CONTENT);
    let (status, error) = f.browser(&member, "PATCH", &format!("/api/v2/skills/{}", ship["id"].as_str().unwrap()), Some(json!({"name":"release","expected_updated_at":ship["updated_at"]}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"]["code"], "skill_name_conflict");
    assert!(error["error"]["message"].as_str().unwrap().contains("Ada Admin"), "{error}");
    // A rename into a name not active on any of the skill's bots succeeds.
    let (status, renamed) = f.browser(&member, "PATCH", &format!("/api/v2/skills/{}", ship["id"].as_str().unwrap()), Some(json!({"name":"ship-it","expected_updated_at":ship["updated_at"]}))).await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    // Inactive names do not collide: after the first owner disables theirs, enabling succeeds.
    assert_eq!(toggle(&f, &f.actor, bot, &first, false).await.0, StatusCode::NO_CONTENT);
    assert_eq!(toggle(&f, &member, bot, &second, true).await.0, StatusCode::NO_CONTENT);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn run_skills_refuses_projects_other_than_the_tenant_transaction() {
    let f = Fixture::new().await;
    bot(&f).await;
    let other = f.project().await;
    let mut tx = store::tenant_tx(&f.runtime, other).await.unwrap();
    assert!(sqlx::query("SELECT * FROM starkbot_run_skills($1)").bind(f.project_id).fetch_all(&mut *tx).await.is_err());
    drop(tx);
    let mut tx = f.runtime.begin().await.unwrap();
    assert!(sqlx::query("SELECT * FROM starkbot_run_skills($1)").bind(f.project_id).fetch_all(&mut *tx).await.is_err());
    drop(tx);
    let mut tx = store::tenant_tx(&f.runtime, f.project_id).await.unwrap();
    assert!(sqlx::query("SELECT * FROM starkbot_run_skills($1)").bind(f.project_id).fetch_all(&mut *tx).await.is_ok());
    drop(tx);
    f.cleanup().await;
}

async fn runtime(f: &Fixture, session: Uuid) -> RunRuntime {
    let run = Uuid::new_v4();
    let holder = Uuid::new_v4();
    f.running_run(session, run, 1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '1 minute'").bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    RunRuntime::new(f.state.clone(), store::session(&row).unwrap(), Fence { pool: f.runtime.clone(), project_id: f.project_id, run_id: run, holder, token: 1 })
}

fn skill_call(arguments: Value) -> ToolCall {
    ToolCall { id: format!("call_{}", Uuid::new_v4().simple()), name: "skill".into(), arguments }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn skill_tool_lists_loads_and_fails_closed_when_disabled_or_escaping() {
    let f = Fixture::new().await;
    let bot = bot(&f).await;
    let deploy = create(&f, &f.actor, "deploy", "# Deploy\nRun the pipeline.").await;
    assert_eq!(toggle(&f, &f.actor, bot, &deploy, true).await.0, StatusCode::NO_CONTENT);
    let session = f.session().await;
    let runtime = runtime(&f, session).await;
    let cancel = CancellationToken::new();

    let listed = skills::execute(&runtime, &skill_call(json!({"op":"list"})), &cancel).await.unwrap();
    assert!(!listed.is_error, "{:?}", listed.content);
    assert_eq!(listed.content["skills"][0]["name"], "deploy");
    assert_eq!(listed.content["skills"][0]["source"], "account");
    assert!(listed.content["repository_errors"][0]["error"].as_str().unwrap().contains("no workspace is bound"));

    let loaded = skills::execute(&runtime, &skill_call(json!({"op":"load","name":"deploy"})), &cancel).await.unwrap();
    assert!(!loaded.is_error, "{:?}", loaded.content);
    assert_eq!(loaded.content["body"], "# Deploy\nRun the pipeline.");
    assert_eq!(loaded.content["source"], "account");

    for arguments in [
        json!({"op":"load","name":"deploy","path":"../../etc/passwd"}),
        json!({"op":"load","name":"deploy","path":"/etc/passwd"}),
        json!({"op":"load","name":"repo/deploy","path":"a/../../x"}),
        json!({"op":"load","name":"deploy","path":"notes.md"}),
        json!({"op":"load","name":"../deploy"}),
        json!({"op":"load"}),
        json!({"op":"delete","name":"deploy"}),
        json!({"op":"list","extra":true}),
    ] {
        let result = skills::execute(&runtime, &skill_call(arguments.clone()), &cancel).await.unwrap();
        assert!(result.is_error, "{arguments}: {:?}", result.content);
    }

    // Disabled mid-run: the next load reads the current row and fails.
    assert_eq!(toggle(&f, &f.actor, bot, &deploy, false).await.0, StatusCode::NO_CONTENT);
    let disabled = skills::execute(&runtime, &skill_call(json!({"op":"load","name":"deploy"})), &cancel).await.unwrap();
    assert!(disabled.is_error, "{:?}", disabled.content);
    assert!(disabled.content["error"].as_str().unwrap().contains("Unknown or inactive skill"));
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn skill_invocations_are_parsed_validated_and_stored_on_user_messages() {
    let f = Fixture::new().await;
    let bot = bot(&f).await;
    let deploy = create(&f, &f.actor, "deploy", "# Deploy").await;
    assert_eq!(toggle(&f, &f.actor, bot, &deploy, true).await.0, StatusCode::NO_CONTENT);
    let session = f.session().await;

    let (status, error) = f.request("POST", &format!("/sessions/{session}/messages"), Some(&f.key), Some(json!({"message":"/skill:missing do it"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    let (status, error) = f.request("POST", &format!("/sessions/{session}/messages"), Some(&f.key), Some(json!({"message":"/skill:repo/deploy do it"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    let (status, accepted) = f.request("POST", &format!("/sessions/{session}/messages"), Some(&f.key), Some(json!({"message":"/skill:deploy ship the release"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let stored: Value = sqlx::query_scalar("SELECT message FROM messages WHERE session_id=$1 AND message->>'role'='user'").bind(session).fetch_one(&f.pool).await.unwrap();
    let stored: Message = serde_json::from_value(stored).unwrap();
    assert_eq!(stored.text, "ship the release");
    assert_eq!(stored.provider_data, Some(json!({"invoke_skill":"deploy"})));
    let (status, transcript) = f.request("GET", &format!("/sessions/{session}/messages"), Some(&f.read_key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(transcript[0]["invoke_skill"], "deploy");
    assert!(transcript[0].get("provider_data").is_none());

    // Embedded token in a queued input.
    let command = Uuid::new_v4();
    let payload = json!({"message":"after that /skill:deploy again","command_id":command});
    let (status, queued) = f.request("POST", &format!("/sessions/{session}/inputs"), Some(&f.key), Some(payload.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    assert_eq!(queued["message"], "after that again");
    assert_eq!(f.request("POST", &format!("/sessions/{session}/inputs"), Some(&f.key), Some(payload)).await.1, queued);
    let invoke: Option<String> = sqlx::query_scalar("SELECT invoke_skill FROM pending_inputs WHERE command_id=$1").bind(command).fetch_one(&f.pool).await.unwrap();
    assert_eq!(invoke.as_deref(), Some("deploy"));
    assert_eq!(f.request("POST", &format!("/sessions/{session}/inputs"), Some(&f.key), Some(json!({"message":"x /skill:nope"}))).await.0, StatusCode::BAD_REQUEST);

    // Steering on the queued run.
    let run = accepted["run_id"].as_str().unwrap();
    assert_eq!(f.request("POST", &format!("/runs/{run}/steer"), Some(&f.key), Some(json!({"message":"/skill:nope"}))).await.0, StatusCode::BAD_REQUEST);
    let (status, steered) = f.request("POST", &format!("/runs/{run}/steer"), Some(&f.key), Some(json!({"message":"/skill:deploy"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{steered}");
    let (message, invoke): (String, Option<String>) = sqlx::query_as("SELECT message,invoke_skill FROM steering WHERE run_id=$1").bind(Uuid::parse_str(run).unwrap()).fetch_one(&f.pool).await.unwrap();
    assert_eq!(message, "Use the `deploy` skill.");
    assert_eq!(invoke.as_deref(), Some("deploy"));

    // Repository index from the transcript's latest skill list result powers validation and autocomplete.
    let call = ToolCall { id: "call_list".into(), name: "skill".into(), arguments: json!({"op":"list"}) };
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls = vec![call.clone()];
    let listing = starkbot_core::ToolResult::success(json!({"op":"list","skills":[
        {"name":"deploy","description":"account","source":"account","hidden":false,"owner_id":f.actor.user_id,"owner_name":"Fixture user"},
        {"name":"repo/deploy","description":"repo deploy","source":"repository","hidden":false},
        {"name":"lint","description":"repo lint","source":"repository","hidden":true}
    ]}));
    let mut tool = Message::text("tool", serde_json::to_string(&listing).unwrap());
    tool.tool_call_id = Some(call.id.clone());
    for message in [&assistant, &tool] {
        sqlx::query("INSERT INTO messages(project_id,session_id,run_id,message) VALUES($1,$2,$3,$4)")
            .bind(f.project_id).bind(session).bind(Uuid::parse_str(run).unwrap()).bind(serde_json::to_value(message).unwrap()).execute(&f.pool).await.unwrap();
    }
    let (status, available) = f.request("GET", &format!("/sessions/{session}/skills"), Some(&f.read_key), None).await;
    assert_eq!(status, StatusCode::OK, "{available}");
    let names: Vec<&str> = available.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["deploy", "repo/deploy", "lint"]);
    let (status, _) = f.request("POST", &format!("/sessions/{session}/inputs"), Some(&f.key), Some(json!({"message":"/skill:lint check"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _) = f.request("POST", &format!("/sessions/{session}/inputs"), Some(&f.key), Some(json!({"message":"/skill:repo/deploy check"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    f.cleanup().await;
}
