//! Renaming and recoloring a bot: its admins and its owner (creator, while a member) may.
use super::test_support::Fixture;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn bot_owner_and_admins_rename_and_recolor_the_bot() {
    let f = Fixture::new().await;
    let (status, created) = f.browser(&f.actor, "POST", "/api/v2/bots", Some(json!({"name":"Old name","color":"#123456"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let bot: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let project: Uuid = serde_json::from_value(created["agent_project_id"].clone()).unwrap();
    let path = format!("/api/v2/bots/{bot}");
    let admin = f.actor(project, "admin", "control").await;
    let member = f.actor(project, "member", "control").await;
    let viewer = f.actor(project, "viewer", "read").await;

    // Owner (an admin here): name and color change, and the agent project follows the name.
    let (status, renamed) = f.browser(&f.actor, "PATCH", &path, Some(json!({"name":"  New name ","color":"#abcdef"}))).await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!((renamed["name"].as_str(), renamed["color"].as_str()), (Some("New name"), Some("#abcdef")));
    assert_eq!(renamed["agent_project"]["name"], "New name Agent");
    let (_, listed) = f.browser(&member, "GET", "/api/v2/bots", None).await;
    let seen: Vec<&Value> = listed["bots"].as_array().unwrap().iter().filter(|b| b["id"] == json!(bot)).collect();
    assert_eq!(seen[0]["name"], "New name", "members see the new name");

    // Owner downgraded to member keeps the right; other members and viewers do not.
    sqlx::query("UPDATE project_memberships SET role='member' WHERE project_id=$1 AND user_id=$2")
        .bind(project).bind(f.actor.user_id).execute(&f.pool).await.unwrap();
    let (status, recolored) = f.browser(&f.actor, "PATCH", &path, Some(json!({"color":"#00ff00"}))).await;
    assert_eq!(status, StatusCode::OK, "{recolored}");
    assert_eq!((recolored["name"].as_str(), recolored["color"].as_str()), (Some("New name"), Some("#00ff00")));
    for actor in [&member, &viewer] {
        assert_eq!(f.browser(actor, "PATCH", &path, Some(json!({"color":"#ff0000"}))).await.0, StatusCode::FORBIDDEN);
    }
    // A non-owner admin may.
    assert_eq!(f.browser(&admin, "PATCH", &path, Some(json!({"name":"Admin name"}))).await.0, StatusCode::OK);
    // Invalid input and non-members.
    assert_eq!(f.browser(&admin, "PATCH", &path, Some(json!({"color":"red"}))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(f.browser(&admin, "PATCH", &path, Some(json!({"name":"   "}))).await.0, StatusCode::BAD_REQUEST);
    let outsider = f.actor(f.project_id, "admin", "control").await;
    assert_eq!(f.browser(&outsider, "PATCH", &path, Some(json!({"color":"#ff0000"}))).await.0, StatusCode::NOT_FOUND);
    // A removed owner loses it.
    sqlx::query("UPDATE project_memberships SET status='removed' WHERE project_id=$1 AND user_id=$2")
        .bind(project).bind(f.actor.user_id).execute(&f.pool).await.unwrap();
    assert_eq!(f.browser(&f.actor, "PATCH", &path, Some(json!({"color":"#ff0000"}))).await.0, StatusCode::NOT_FOUND);

    // The policy itself refuses a plain member's direct update.
    let mut tx = f.runtime.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.user_id',$1,true)").bind(member.user_id.to_string()).execute(&mut *tx).await.unwrap();
    let updated = sqlx::query("UPDATE bots SET color='#ff0000' WHERE id=$1").bind(bot).execute(&mut *tx).await.unwrap().rows_affected();
    assert_eq!(updated, 0);
    drop(tx);
    let color: String = sqlx::query_scalar("SELECT color FROM bots WHERE id=$1").bind(bot).fetch_one(&f.pool).await.unwrap();
    assert_eq!(color, "#00ff00");
    f.cleanup().await;
}
