use super::test_support::Fixture;
use axum::http::StatusCode;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn role_scope_intersection_and_bound_tenants_are_enforced_by_consumers() {
    let f = Fixture::new().await;
    let viewer = f.actor(f.project_id, "viewer", "admin").await;
    let member = f.actor(f.project_id, "member", "control").await;
    let admin_read = f.additional_key(&f.actor, "read").await;
    for (actor, key) in [(&viewer, &viewer.key), (&f.actor, &admin_read)] {
        let mut actor = actor.clone();
        actor.key = key.clone();
        let (status, _) = f
            .command_as(
                &actor,
                Uuid::new_v4(),
                "channel.create",
                f.project_id,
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
            f.project_id,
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
    assert!(
        me["projects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["id"] == json!(f.project_id))
    );
    let foreign_project = f.project().await;
    let foreign_actor = f.actor(foreign_project, "admin", "admin").await;
    let (status, _) = f
        .request(
            "GET",
            &format!("/api/v2/projects/{foreign_project}/channels"),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, channels) = f
        .request(
            "GET",
            &format!("/api/v2/projects/{foreign_project}/channels"),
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
async fn invitations_are_email_bound_one_use_and_last_admin_cannot_be_removed() {
    let f = Fixture::new().await;
    let target = f.actor(f.project().await, "admin", "admin").await;
    let wrong = f.actor(f.project().await, "admin", "admin").await;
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
    assert_eq!(accepted["project_id"], json!(f.project_id));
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
        "SELECT count(*) FROM project_memberships WHERE project_id=$1 AND user_id=$2 AND status='active'",
    )
    .bind(f.project_id)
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
    for change in [json!({"role":"member"}), json!({"remove":true})] {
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
        sqlx::query_scalar("SELECT id FROM project_memberships WHERE project_id=$1 AND user_id=$2")
            .bind(f.project_id)
            .bind(target.user_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let (status, _) = f
        .browser(
            &f.actor,
            "PATCH",
            &format!("/members/{accepted_membership}"),
            Some(json!({"role":"admin"})),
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
async fn removed_member_cannot_rejoin_with_an_invitation_issued_before_acceptance() {
    let f = Fixture::new().await;
    let target = f.actor(f.project().await, "admin", "admin").await;
    let mut tokens = vec![];
    for _ in 0..2 {
        let (status, invitation) = f
            .browser(
                &f.actor,
                "POST",
                "/invitations",
                Some(json!({"email":target.email,"role":"admin"})),
            )
            .await;
        assert!(status.is_success(), "{invitation}");
        tokens.push(invitation["token"].as_str().unwrap().to_owned());
    }
    assert!(
        f.browser(
            &target,
            "POST",
            "/api/v2/invitations/accept",
            Some(json!({"token":tokens[0]}))
        )
        .await
        .0
        .is_success()
    );
    let membership: Uuid =
        sqlx::query_scalar("SELECT id FROM project_memberships WHERE project_id=$1 AND user_id=$2")
            .bind(f.project_id)
            .bind(target.user_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(
        f.browser(
            &f.actor,
            "PATCH",
            &format!("/members/{membership}"),
            Some(json!({"remove":true}))
        )
        .await
        .0
        .is_success()
    );
    let (status, replayed) = f
        .browser(
            &target,
            "POST",
            "/api/v2/invitations/accept",
            Some(json!({"token":tokens[1]})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an invitation issued before acceptance must not survive removal: {replayed}"
    );
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM project_memberships WHERE project_id=$1 AND user_id=$2 AND status='active'",
    )
    .bind(f.project_id)
    .bind(target.user_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(active, 0, "removal must remain effective");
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
    let project_b = f.project().await;
    let actor_b = f.actor(project_b, "admin", "admin").await;
    let created = f
        .command("channel.create", f.project_id, json!({"name":"tenant a"}))
        .await;
    let channel_a: Uuid = serde_json::from_value(created["channel"]["id"].clone()).unwrap();
    let (status, body) = f
        .command_as(
            &actor_b,
            Uuid::new_v4(),
            "channel.create",
            project_b,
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
    for project in [f.project_id, project_b, f.project_id, project_b] {
        let mut tx = reused.begin().await.unwrap();
        sqlx::query("SELECT set_config('app.project_id',$1,true)")
            .bind(project.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let visible: Vec<Uuid> = sqlx::query_scalar("SELECT project_id FROM channels")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert!(!visible.is_empty());
        assert!(visible.iter().all(|id| *id == project));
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
    let cross=sqlx::query("INSERT INTO chat_messages(id,project_id,channel_id,author_id,body,position) VALUES($1,$2,$3,$4,'forbidden',1)").bind(Uuid::new_v4()).bind(project_b).bind(channel_a).bind(actor_b.user_id).execute(&f.pool).await.unwrap_err();
    assert_eq!(
        cross.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23503")
    );
    let (status, _) = f
        .request(
            "GET",
            &format!("/api/v2/projects/{project_b}/channels/{channel_a}"),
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
async fn simultaneous_admin_departures_cannot_remove_the_last_current_admin() {
    let f = Fixture::new().await;
    let second = f.actor(f.project_id, "admin", "admin").await;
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
    let admins: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM project_memberships WHERE project_id=$1 AND role='admin' AND status='active'",
    )
    .bind(f.project_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(admins, 1);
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

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn browser_creation_grants_real_admin_and_keys_never_expand_their_project() {
    let f = Fixture::new().await;
    let before: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM projects),(SELECT count(*) FROM users),(SELECT count(*) FROM project_memberships)",
    ).fetch_one(&f.pool).await.unwrap();
    let (status, _) = f
        .request(
            "POST",
            "/api/v2/projects",
            Some(&f.key),
            Some(json!({"name":"not bearer authority"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM projects),(SELECT count(*) FROM users),(SELECT count(*) FROM project_memberships)",
    ).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        before, after,
        "a project credential cannot create tenants, accounts or memberships"
    );

    let (status, project) = f
        .browser(
            &f.actor,
            "POST",
            "/api/v2/projects",
            Some(json!({"name":"  Independent project  "})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project_id: Uuid = serde_json::from_value(project["id"].clone()).unwrap();
    assert_ne!(project_id, f.project_id);
    assert_eq!(project["name"], "Independent project");
    assert_eq!(project["role"], "admin");
    assert!(project.get("repo").is_none() && project.get("source_kind").is_none());
    let bot: Uuid = sqlx::query_scalar("SELECT bot_id FROM projects WHERE id=$1")
        .bind(project_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(bot, project_id, "a created project is its bot's agent context");
    assert!(project["created_at"].is_string());
    assert!(project.get("integration_id").is_none());
    let membership: (String, String) = sqlx::query_as(
        "SELECT role,status FROM project_memberships WHERE project_id=$1 AND user_id=$2",
    )
    .bind(project_id)
    .bind(f.actor.user_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(membership, ("admin".into(), "active".into()));
    let channel = sqlx::query("SELECT id,name,is_default FROM channels WHERE project_id=$1")
        .bind(project_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(json!(channel.get::<Uuid, _>("id")), project["channel_id"]);
    assert_eq!(channel.get::<String, _>("name"), "Independent project");
    assert!(channel.get::<bool, _>("is_default"));
    let path = format!("/api/v2/projects/{project_id}");
    let (status, detail) = f.browser(&f.actor, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail, project);
    assert_eq!(
        f.request("GET", &path, Some(&f.key), None).await.0,
        StatusCode::FORBIDDEN,
        "even the same account's key cannot cross its bound project"
    );
    let (status, me) = f.browser(&f.actor, "GET", "/api/v2/me", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        me["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == json!(project_id) && p["role"] == "admin")
    );
    let (status, bound_me) = f.request("GET", "/api/v2/me", Some(&f.key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bound_me["projects"].as_array().unwrap().len(), 1);
    assert_eq!(bound_me["projects"][0]["id"], json!(f.project_id));
    let (status, directory) = f
        .request("GET", "/api/v2/projects", Some(&f.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(directory["projects"].as_array().unwrap().len(), 1);
    assert_eq!(directory["projects"][0]["id"], json!(f.project_id));
    assert_eq!(directory["has_more"], false);
    let (status, first) = f
        .browser(&f.actor, "GET", "/api/v2/projects?limit=1", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["projects"].as_array().unwrap().len(), 1);
    assert_eq!(first["has_more"], true);
    let (status, second) = f
        .browser(
            &f.actor,
            "GET",
            &format!(
                "/api/v2/projects?limit=1&after={}",
                first["next_after"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["projects"].as_array().unwrap().len(), 1);
    assert_ne!(first["projects"][0]["id"], second["projects"][0]["id"]);
    assert_eq!(second["has_more"], false);
    let (status, repo_project) = f.browser(
        &f.actor, "POST", "/api/v2/projects",
        Some(json!({"name":"Source metadata only","repo":"fixture/repository","source_kind":"repo"})),
    ).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "projects carry no source: {repo_project}");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn creator_admin_can_invite_admins_and_removed_members_lose_request_authority() {
    let f = Fixture::new().await;
    let target = f.actor(f.project().await, "admin", "admin").await;
    let (status, invitation) = f
        .browser(
            &f.actor,
            "POST",
            "/invitations",
            Some(json!({"email":target.email,"role":"admin"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{invitation}");
    let (status, _) = f
        .request(
            "POST",
            "/api/v2/invitations/accept",
            Some(&target.key),
            Some(json!({"token":invitation["token"]})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "keys cannot create memberships"
    );
    let (status, accepted) = f
        .browser(
            &target,
            "POST",
            "/api/v2/invitations/accept",
            Some(json!({"token":invitation["token"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let target_membership: Uuid = sqlx::query_scalar(
        "SELECT id FROM project_memberships WHERE project_id=$1 AND user_id=$2 AND role='admin'",
    )
    .bind(f.project_id)
    .bind(target.user_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let (status, _) = f
        .browser(
            &f.actor,
            "PATCH",
            &format!("/members/{target_membership}"),
            Some(json!({"role":"owner"})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "admin/member/viewer are the only project roles"
    );
    let current_member_path = f.path(&format!("/members/{}", f.actor.membership_id));
    let (status, _) = f
        .request(
            "PATCH",
            &current_member_path,
            Some(&f.key),
            Some(json!({"remove":true})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "keys cannot manage memberships"
    );
    let (status, _) = f
        .browser(
            &target,
            "PATCH",
            &current_member_path,
            Some(json!({"role":"member"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.request("GET", "/channels", Some(&f.key), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.browser(
            &f.actor,
            "POST",
            "/invitations",
            Some(json!({"email":target.email,"role":"viewer"})),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.browser(&f.actor, "GET", "/channels", None).await.0,
        StatusCode::OK
    );
    let (status, _) = f
        .browser(&target, "DELETE", &current_member_path, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.browser(&f.actor, "GET", "/channels", None).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, me) = f.browser(&f.actor, "GET", "/api/v2/me", None).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "browser accounts remain global after losing a project"
    );
    assert!(
        !me["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == json!(f.project_id))
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_creation_rolls_back_membership_default_channel_and_activity_together() {
    let f = Fixture::new().await;
    let before: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM projects),(SELECT count(*) FROM project_memberships),(SELECT count(*) FROM channels),(SELECT count(*) FROM realtime_events)",
    ).fetch_one(&f.pool).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION reject_project_event() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='project.created' THEN RAISE EXCEPTION 'injected project event failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_project_event BEFORE INSERT ON realtime_events FOR EACH ROW EXECUTE FUNCTION reject_project_event();")
        .execute(&f.pool).await.unwrap();
    let (status, _) = f
        .browser(
            &f.actor,
            "POST",
            "/api/v2/projects",
            Some(json!({"name":"rolled back"})),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let after: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM projects),(SELECT count(*) FROM project_memberships),(SELECT count(*) FROM channels),(SELECT count(*) FROM realtime_events)",
    ).fetch_one(&f.pool).await.unwrap();
    assert_eq!(before, after);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn device_keys_are_single_use_project_bound_and_recheck_membership_version() {
    let f = Fixture::new().await;
    let (status, device) = f.request("POST", "/api/v2/device/start", None, None).await;
    assert_eq!(status, StatusCode::OK, "{device}");
    let approval =
        json!({"user_code":device["user_code"],"project_id":f.project_id,"scope":"control"});
    assert_eq!(
        f.request(
            "POST",
            "/api/v2/device/approve",
            Some(&f.key),
            Some(approval.clone()),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, result) = f
        .browser(&f.actor, "POST", "/api/v2/device/approve", Some(approval))
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let poll = json!({"device_code":device["device_code"]});
    let (status, result) = f
        .request("POST", "/api/v2/device/poll", None, Some(poll.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["project_id"], json!(f.project_id));
    assert_eq!(result["status"], "approved");
    let issued_key = result["key"].as_str().unwrap();
    assert_eq!(
        f.request("GET", "/channels", Some(issued_key), None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.request("POST", "/api/v2/device/poll", None, Some(poll),)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (_, pending) = f.request("POST", "/api/v2/device/start", None, None).await;
    let (status, result) = f
        .browser(
            &f.actor,
            "POST",
            "/api/v2/device/approve",
            Some(
                json!({"user_code":pending["user_code"],"project_id":f.project_id,"scope":"admin"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let second_admin = f.actor(f.project_id, "admin", "admin").await;
    let (status, result) = f
        .browser(
            &second_admin,
            "PATCH",
            &format!("/members/{}", f.actor.membership_id),
            Some(json!({"role":"viewer"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        f.request(
            "POST",
            "/api/v2/device/poll",
            None,
            Some(json!({"device_code":pending["device_code"]})),
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
        "device approval cannot survive a membership authority change"
    );
    assert_eq!(
        f.request("GET", "/channels", Some(issued_key), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (_, pending) = f.request("POST", "/api/v2/device/start", None, None).await;
    assert_eq!(f.browser(
        &f.actor, "POST", "/api/v2/device/approve",
        Some(json!({"user_code":pending["user_code"],"project_id":f.project_id,"scope":"control"})),
    ).await.0, StatusCode::FORBIDDEN, "viewer cannot mint control authority");
    let (status, result) = f
        .browser(
            &f.actor,
            "POST",
            "/api/v2/device/approve",
            Some(
                json!({"user_code":pending["user_code"],"project_id":f.project_id,"scope":"read"}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    f.cleanup().await;
}
