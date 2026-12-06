//! Sign-in abuse limits and session safety: send and device-start rate limits (429 with
//! `Retry-After`), the pending device cap, magic-link/code session swaps, and admission
//! of an allowed-domain alias of a disabled user.
use crate::auth_tests::{Auth, Fixture, PUBLIC_URL};
use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt;

impl Fixture {
    /// `POST path` with `body`, from client `ip` (`X-Forwarded-For`) and an optional session cookie.
    async fn post_from(&self, path: &str, ip: &str, cookie: Option<&str>, body: Value) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, PUBLIC_URL)
            .header("x-forwarded-for", format!("6.6.6.6, {ip}"));
        if let Some(token) = cookie {
            request = request.header(header::COOKIE, format!("starkbot_session={token}"));
        }
        let response = self.app.clone().oneshot(request.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

fn retry_after(headers: &HeaderMap) -> u64 {
    headers.get(header::RETRY_AFTER).expect("Retry-After").to_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn sign_in_sends_are_limited_per_email_and_client_ip_and_a_resend_cannot_destroy_a_fresh_code() {
    let f = Fixture::new(&[("TRUST_PROXY_HEADERS", "1")]).await;
    let send = |email: &str, ip: &str, path: &'static str| {
        let body = json!({"email":email});
        let ip = ip.to_owned();
        let f = &f;
        async move { f.post_from(path, &ip, None, body).await }
    };
    assert_eq!(send("admin@example.com", "1.1.1.1", "/api/v3/auth/code").await.0, StatusCode::OK);
    let code = f.delivery.last("admin@example.com", "email");
    // A second send within 30 s, by code or link and from any IP, is refused: the
    // outstanding code is not replaced.
    for (ip, path) in [("1.1.1.1", "/api/v3/auth/code"), ("9.9.9.9", "/api/v3/auth/magic-link")] {
        let (status, headers, body) = send("admin@example.com", ip, path).await;
        assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")), "{body}");
        assert!((1..=30).contains(&retry_after(&headers)));
    }
    let (status, _, body) = f.post_from("/api/v3/auth/code/verify", "1.1.1.1", None, json!({"email":"admin@example.com","code":code})).await;
    assert_eq!(status, StatusCode::OK, "the first code still works: {body}");

    // 20 sends per client IP per hour (the rightmost X-Forwarded-For entry); another IP is unaffected.
    for n in 1..20 {
        assert_eq!(send(&format!("user{n}@example.com"), "1.1.1.1", "/api/v3/auth/code").await.0, StatusCode::OK, "send {n}");
    }
    let (status, headers, _) = send("user20@example.com", "1.1.1.1", "/api/v3/auth/code").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(retry_after(&headers) > 30);
    assert_eq!(send("user20@example.com", "2.2.2.2", "/api/v3/auth/code").await.0, StatusCode::OK);
}

#[tokio::test]
async fn one_sender_cannot_use_up_an_email_and_plus_aliases_share_its_buckets() {
    let f = Fixture::new(&[("CLIENT_IP_HEADER", "cf-connecting-ip")]).await;
    let send = |email: String, ip: &'static str| {
        let f = &f;
        async move {
            let request = Request::post("/api/v3/auth/code")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, PUBLIC_URL)
                .header("x-forwarded-for", "107.5.122.36, 172.70.100.99, 10.30.207.194")
                .header("cf-connecting-ip", ip)
                .body(Body::from(json!({"email":email}).to_string()))
                .unwrap();
            f.app.clone().oneshot(request).await.unwrap().status()
        }
    };
    // `+tag` aliases are one mailbox: the 30 s bucket is shared.
    assert_eq!(send("Bob+1@example.com".into(), "6.6.6.6").await, StatusCode::OK);
    assert_eq!(send("bob+2@example.com".into(), "6.6.6.6").await, StatusCode::TOO_MANY_REQUESTS);
    // One attacker IP gets five sends an hour to the address, however it is spelled.
    for n in 2..=5 {
        f.state.limits.forget("sign-in:email-burst:");
        assert_eq!(send(format!("bob+{n}@example.com"), "6.6.6.6").await, StatusCode::OK, "send {n}");
    }
    f.state.limits.forget("sign-in:email-burst:");
    assert_eq!(send("bob+6@example.com".into(), "6.6.6.6").await, StatusCode::TOO_MANY_REQUESTS);
    // The owner, from another IP, still gets a code.
    assert_eq!(send("bob@example.com".into(), "107.5.122.36").await, StatusCode::OK);
    assert!(!f.delivery.last("bob@example.com", "email").is_empty());
    // Residual risk: several IPs together still use up the address's ten per hour.
    for ip in ["8.8.8.8", "8.8.8.8", "8.8.8.8", "8.8.4.4"] {
        f.state.limits.forget("sign-in:email-burst:");
        assert_eq!(send("bob@example.com".into(), ip).await, StatusCode::OK);
    }
    f.state.limits.forget("sign-in:email-burst:");
    assert_eq!(send("bob@example.com".into(), "9.9.9.9").await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn device_starts_are_limited_per_client_ip_and_by_the_pending_total() {
    let f = Fixture::new(&[("TRUST_PROXY_HEADERS", "1")]).await;
    for n in 0..10 {
        assert_eq!(f.post_from("/api/v3/device/start", "1.1.1.1", None, json!({})).await.0, StatusCode::OK, "start {n}");
    }
    let (status, headers, _) = f.post_from("/api/v3/device/start", "1.1.1.1", None, json!({})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(retry_after(&headers) > 60);
    // 500 pending authorizations in total refuse every further start.
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<490)
         INSERT INTO device_authorizations(id,device_hash,user_code_hash,expires_at,created_at)
         SELECT lower(hex(randomblob(16))),hex(randomblob(32)),hex(randomblob(32)),'2999-01-01T00:00:00.000000Z','2026-01-01T00:00:00.000000Z' FROM n",
    )
    .execute(&f.state.db.writer)
    .await
    .unwrap();
    let (status, headers, _) = f.post_from("/api/v3/device/start", "2.2.2.2", None, json!({})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.get(header::RETRY_AFTER).is_some());
    // An unknown device code is refused without a write.
    let (status, _, _) = f.call("POST", "/api/v3/device/poll", Auth::None, Some(json!({"device_code":"nope"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn verifying_as_another_user_needs_replace_session_and_leaves_the_link_usable() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    // A magic link for a different user, opened in the admin's browser.
    f.state.limits.reset();
    f.call("POST", "/api/v3/auth/magic-link", Auth::None, Some(json!({"email":"mallory@example.com"}))).await;
    let token = f.delivery.last("mallory@example.com", "magic_link");
    // The page can ask first: the preview names both addresses and uses nothing up.
    let (status, _, preview) = f.post_from("/api/v3/auth/magic-link/preview", "1.1.1.1", Some(&admin.token), json!({"token":token})).await;
    assert_eq!((status, preview), (StatusCode::OK, json!({"email":"mallory@example.com","current_email":"admin@example.com"})));
    assert_eq!(f.post_from("/api/v3/auth/magic-link/preview", "1.1.1.1", None, json!({"token":"unknown"})).await.0, StatusCode::BAD_REQUEST);
    let (status, headers, body) = f.post_from("/api/v3/auth/magic-link/verify", "1.1.1.1", Some(&admin.token), json!({"token":token})).await;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("session_exists")), "{body}");
    assert_eq!((body["error"]["current_email"].as_str(), body["error"]["email"].as_str()), (Some("admin@example.com"), Some("mallory@example.com")));
    assert!(headers.get(header::SET_COOKIE).is_none());
    assert_eq!(f.call("GET", "/api/v3/me", Auth::Browser(&admin), None).await.2["user"]["email"], "admin@example.com");
    // Confirmed, the same (unused) link signs in.
    let (status, headers, body) =
        f.post_from("/api/v3/auth/magic-link/verify", "1.1.1.1", Some(&admin.token), json!({"token":token,"replace_session":true})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(headers.get(header::SET_COOKIE).is_some());
    // The same user's link, and a code for another user, follow the same rule.
    f.state.limits.reset();
    f.call("POST", "/api/v3/auth/magic-link", Auth::None, Some(json!({"email":"admin@example.com"}))).await;
    let own = f.delivery.last("admin@example.com", "magic_link");
    assert_eq!(f.post_from("/api/v3/auth/magic-link/verify", "1.1.1.1", Some(&admin.token), json!({"token":own})).await.0, StatusCode::OK);
    f.call("POST", "/api/v3/auth/code", Auth::None, Some(json!({"email":"bob@example.com"}))).await;
    let code = f.delivery.last("bob@example.com", "email");
    let verify = json!({"email":"bob@example.com","code":code});
    assert_eq!(f.post_from("/api/v3/auth/code/verify", "1.1.1.1", Some(&admin.token), verify).await.0, StatusCode::CONFLICT);
    let verify = json!({"email":"bob@example.com","code":code,"replace_session":true});
    assert_eq!(f.post_from("/api/v3/auth/code/verify", "1.1.1.1", Some(&admin.token), verify).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_disabled_user_cannot_rejoin_an_allowed_domain_under_a_plus_alias() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (_, body, _) = f.sign_in("bob@example.com").await;
    let bob = body["user"]["id"].as_str().unwrap().to_owned();
    let (status, _, _) = f.call("PATCH", &format!("/api/v3/members/{bob}"), Auth::Browser(&admin), Some(json!({"disabled":true}))).await;
    assert_eq!(status, StatusCode::OK);
    for alias in ["bob+x@example.com", "Bob+other@Example.com"] {
        let (status, body, browser) = f.sign_in(alias).await;
        assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::FORBIDDEN, Some("not_admitted")), "{alias}: {body}");
        assert!(browser.is_none());
    }
    assert_eq!(f.count("SELECT count(*) FROM users").await, 2);
    // Another address on the domain still joins.
    assert_eq!(f.sign_in("bobby@example.com").await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_grant_of_an_unknown_bot_is_not_found() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let (status, _, body) = f.call("GET", &format!("/api/v3/bots/{}/secrets/grant", uuid::Uuid::new_v4()), Auth::Browser(&admin), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[test]
fn trust_proxy_headers_is_a_count_of_trusted_proxies() {
    let dir = crate::db::tests::TempDir::new();
    let parse = |value: Option<&str>| {
        crate::config::Config::from_lookup(|name| match name {
            "TRUST_PROXY_HEADERS" => value.map(str::to_owned),
            "DATA_DIR" => Some(dir.0.display().to_string()),
            "INTEGRATION_ENCRYPTION_KEY" | "SECRET_STORE_ENCRYPTION_KEY" => Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
            _ => None,
        })
        .map(|config| config.trusted_proxy_hops)
    };
    assert_eq!(parse(None).unwrap(), 0);
    assert_eq!(parse(Some("true")).unwrap(), 1);
    assert_eq!(parse(Some("2")).unwrap(), 2);
    assert_eq!(parse(Some("false")).unwrap(), 0);
    assert!(parse(Some("9")).is_err() && parse(Some("yes")).is_err());
}

#[test]
fn client_ip_header_is_a_lowercased_header_name() {
    let dir = crate::db::tests::TempDir::new();
    let parse = |value: Option<&str>| {
        crate::config::Config::from_lookup(|name| match name {
            "CLIENT_IP_HEADER" => value.map(str::to_owned),
            "DATA_DIR" => Some(dir.0.display().to_string()),
            "INTEGRATION_ENCRYPTION_KEY" | "SECRET_STORE_ENCRYPTION_KEY" => Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
            _ => None,
        })
        .map(|config| config.client_ip_header)
    };
    assert_eq!(parse(None).unwrap(), None);
    assert_eq!(parse(Some(" CF-Connecting-IP ")).unwrap().as_deref(), Some("cf-connecting-ip"));
    assert!(parse(Some("not a header")).is_err());
}
