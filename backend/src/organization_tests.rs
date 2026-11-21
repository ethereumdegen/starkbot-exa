use super::test_support::Fixture;
use axum::http::StatusCode;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn role_scope_intersection_and_bound_tenants_are_enforced_by_consumers() {
    let f = Fixture::new().await;
    let viewer = f.actor(f.org_id, "viewer", "admin").await;
    let member = f.actor(f.org_id, "member", "control").await;
    let owner_read = f.additional_key(&f.actor, "read").await;
    for (actor, key) in [(&viewer, &viewer.key), (&f.actor, &owner_read)] {
        let mut actor = actor.clone();
        actor.key = key.clone();
        let (status, _) = f
            .command_as(
                &actor,
                Uuid::new_v4(),
                "channel.create",
                f.org_id,
                json!({"name":"denied"}),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "role and key scope must intersect"
        );
    }
    let (status, created) = f
        .command_as(
            &member,
            Uuid::new_v4(),
            "channel.create",
            f.org_id,
            json!({"name":"permitted"}),
        )
        .await;
    assert!(status.is_success(), "{created}");
    let channel: Uuid = serde_json::from_value(created["channel"]["id"].clone()).unwrap();
    let (status, me) = f
        .request("GET", "/api/v2/me", Some(&member.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["user"]["id"], json!(member.user_id));
    assert_eq!(me["org_id"], json!(f.org_id));
    assert!(
        me["organizations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["id"] == json!(f.org_id))
    );
    let foreign_org = f.organization().await;
    let foreign_actor = f.actor(foreign_org, "owner", "admin").await;
    let (status, _) = f
        .request(
            "GET",
            &format!("/api/v2/orgs/{foreign_org}/channels"),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, channels) = f
        .request(
            "GET",
            &format!("/api/v2/orgs/{foreign_org}/channels"),
            Some(&foreign_actor.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        channels["channels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != json!(channel))
    );
    // An admin-scoped bearer is still not a browser's authority to mint credentials.
    let (status, _) = f
        .request(
            "POST",
            "/keys",
            Some(&f.key),
            Some(json!({"name":"escalation","scope":"admin"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn invitations_are_email_bound_one_use_and_last_owner_cannot_be_removed() {
    let f = Fixture::new().await;
    let target = f.actor(f.organization().await, "owner", "admin").await;
    let wrong = f.actor(f.organization().await, "owner", "admin").await;
    let (status, invitation) = f
        .browser(
            &f.actor,
            "POST",
            "/invitations",
            Some(json!({"email":target.email,"role":"member"})),
        )
        .await;
    assert!(status.is_success(), "{invitation}");
    let token = invitation["token"].as_str().unwrap();
    let (status, preview) = f
        .request("GET", &format!("/auth/invites/{token}"), None, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["email"], target.email);
    assert_eq!(
        f.browser(
            &wrong,
            "POST",
            "/api/v2/invitations/accept",
            Some(json!({"token":token}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, accepted) = f
        .browser(
            &target,
            "POST",
            "/api/v2/invitations/accept",
            Some(json!({"token":token})),
        )
        .await;
    assert!(status.is_success(), "{accepted}");
    assert_eq!(accepted["org_id"], json!(f.org_id));
    let (status, _) = f
        .browser(
            &target,
            "POST",
            "/api/v2/invitations/accept",
            Some(json!({"token":token})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "invitation replay must not create another membership"
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM memberships WHERE org_id=$1 AND user_id=$2 AND status='active'",
    )
    .bind(f.org_id)
    .bind(target.user_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    let (status, revocable) = f
        .browser(
            &f.actor,
            "POST",
            "/invitations",
            Some(json!({"email":wrong.email,"role":"viewer"})),
        )
        .await;
    assert!(status.is_success(), "{revocable}");
    assert!(
        f.browser(
            &f.actor,
            "DELETE",
            &format!("/invitations/{}", revocable["id"].as_str().unwrap()),
            None
        )
        .await
        .0
        .is_success()
    );
    let revoked_token = revocable["token"].as_str().unwrap();
    assert_eq!(
        f.request("GET", &format!("/auth/invites/{revoked_token}"), None, None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.browser(
            &wrong,
            "POST",
            "/api/v2/invitations/accept",
            Some(json!({"token":revoked_token}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    for change in [json!({"role":"admin"}), json!({"remove":true})] {
        let (status, _) = f
            .browser(
                &f.actor,
                "PATCH",
                &format!("/members/{}", f.actor.membership_id),
                Some(change),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    let accepted_membership: Uuid =
        sqlx::query_scalar("SELECT id FROM memberships WHERE org_id=$1 AND user_id=$2")
            .bind(f.org_id)
            .bind(target.user_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let (status, _) = f
        .browser(
            &f.actor,
            "PATCH",
            &format!("/members/{accepted_membership}"),
            Some(json!({"role":"owner"})),
        )
        .await;
    assert!(status.is_success());
    let (status, _) = f
        .browser(
            &f.actor,
            "PATCH",
            &format!("/members/{}", f.actor.membership_id),
            Some(json!({"role":"member"})),
        )
        .await;
    assert!(status.is_success());
    assert_eq!(
        f.request("GET", "/channels", Some(&f.key), None).await.0,
        StatusCode::UNAUTHORIZED,
        "membership-version changes invalidate previously minted keys"
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn browser_csrf_explicit_bad_bearer_logout_and_key_revocation_are_effective() {
    let f = Fixture::new().await;
    let path = f.path("/keys");
    let cookie = format!("starkbot_session={}", f.actor.cookie);
    assert_eq!(
        f.request_headers(
            "POST",
            &path,
            &[("cookie", cookie.clone())],
            Some(json!({"name":"no csrf","scope":"read"}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.request_headers(
            "GET",
            "/api/v2/me",
            &[
                ("cookie", cookie),
                ("authorization", "Bearer invalid-explicit-credential".into())
            ],
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, key) = f
        .browser(
            &f.actor,
            "POST",
            "/keys",
            Some(json!({"name":"revocable","scope":"read"})),
        )
        .await;
    assert!(status.is_success(), "{key}");
    let material = key["key"].as_str().unwrap();
    assert_eq!(
        f.request("GET", "/channels", Some(material), None).await.0,
        StatusCode::OK
    );
    let (status, listed) = f.browser(&f.actor, "GET", "/keys", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !listed.to_string().contains(material),
        "list API must never return raw key material"
    );
    assert!(
        f.browser(
            &f.actor,
            "DELETE",
            &format!("/keys/{}", key["id"].as_str().unwrap()),
            None
        )
        .await
        .0
        .is_success()
    );
    assert_eq!(
        f.request("GET", "/channels", Some(material), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        f.browser(&f.actor, "POST", "/auth/logout", None)
            .await
            .0
            .is_success()
    );
    assert_eq!(
        f.browser(&f.actor, "GET", "/api/v2/me", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn rls_connection_reuse_resets_scope_and_composite_references_reject_cross_tenant_rows() {
    let f = Fixture::new().await;
    let org_b = f.organization().await;
    let actor_b = f.actor(org_b, "owner", "admin").await;
    let created = f
        .command("channel.create", f.org_id, json!({"name":"tenant a"}))
        .await;
    let channel_a: Uuid = serde_json::from_value(created["channel"]["id"].clone()).unwrap();
    let (status, body) = f
        .command_as(
            &actor_b,
            Uuid::new_v4(),
            "channel.create",
            org_b,
            json!({"name":"tenant b"}),
        )
        .await;
    assert!(status.is_success(), "{body}");
    let reused = f.single_runtime().await;
    let privileges =
        sqlx::query("SELECT rolsuper,rolbypassrls FROM pg_roles WHERE rolname=current_user")
            .fetch_one(&reused)
            .await
            .unwrap();
    assert!(!privileges.get::<bool, _>("rolsuper"));
    assert!(!privileges.get::<bool, _>("rolbypassrls"));
    // This dedicated runtime pool has one connection, returned between transactions.
    for org in [f.org_id, org_b, f.org_id, org_b] {
        let mut tx = reused.begin().await.unwrap();
        sqlx::query("SELECT set_config('starkbot.org_id',$1,true)")
            .bind(org.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let visible: Vec<Uuid> = sqlx::query_scalar("SELECT org_id FROM channels")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert!(!visible.is_empty());
        assert!(visible.iter().all(|id| *id == org));
        tx.commit().await.unwrap();
        let unscoped: i64 = sqlx::query_scalar("SELECT count(*) FROM channels")
            .fetch_one(&reused)
            .await
            .unwrap();
        assert_eq!(
            unscoped, 0,
            "transaction-local tenant context must not leak through pool reuse"
        );
    }
    // Use fixture admin connection so this assertion proves the FK, not merely RLS.
    let cross=sqlx::query("INSERT INTO chat_messages(id,org_id,channel_id,author_id,body,position) VALUES($1,$2,$3,$4,'forbidden',1)").bind(Uuid::new_v4()).bind(org_b).bind(channel_a).bind(actor_b.user_id).execute(&f.pool).await.unwrap_err();
    assert_eq!(
        cross.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23503")
    );
    let (status, _) = f
        .request(
            "GET",
            &format!("/api/v2/orgs/{org_b}/channels/{channel_a}"),
            Some(&actor_b.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    reused.close().await;
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn simultaneous_owner_departures_cannot_remove_the_last_current_owner() {
    let f = Fixture::new().await;
    let second = f.actor(f.org_id, "owner", "admin").await;
    let path_first = format!("/members/{}", f.actor.membership_id);
    let path_second = format!("/members/{}", second.membership_id);
    let (first, second_result) = tokio::join!(
        f.browser(&f.actor, "PATCH", &path_first, Some(json!({"remove":true}))),
        f.browser(&second, "PATCH", &path_second, Some(json!({"remove":true})))
    );
    assert_eq!(
        usize::from(first.0.is_success()) + usize::from(second_result.0.is_success()),
        1,
        "{first:?} {second_result:?}"
    );
    assert_eq!(
        if first.0.is_success() {
            second_result.0
        } else {
            first.0
        },
        StatusCode::CONFLICT
    );
    let owners: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM memberships WHERE org_id=$1 AND role='owner' AND status='active'",
    )
    .bind(f.org_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(owners, 1);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn startup_guard_accepts_restricted_runtime_and_rejects_admin_and_writable_definer_schema() {
    let f = Fixture::new().await;
    f.state.validate_runtime_database().await.unwrap();
    let mut unsafe_state = f.state.clone();
    unsafe_state.db = Some(f.pool.clone());
    assert!(unsafe_state.validate_runtime_database().await.is_err());
    let role: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&f.runtime)
        .await
        .unwrap();
    assert!(
        role.starts_with("sbe_runtime_")
            && role.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    );
    sqlx::query(&format!("GRANT CREATE ON SCHEMA public TO {role}"))
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(
        f.state.validate_runtime_database().await.is_err(),
        "runtime must not be able to replace public-search_path SECURITY DEFINER dependencies"
    );
    sqlx::query(&format!("REVOKE CREATE ON SCHEMA public FROM {role}"))
        .execute(&f.pool)
        .await
        .unwrap();
    f.state.validate_runtime_database().await.unwrap();
    f.cleanup().await;
}
