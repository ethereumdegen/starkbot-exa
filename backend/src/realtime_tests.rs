use super::test_support::{Actor, Fixture};
use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::time::Duration;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use uuid::Uuid;

async fn scope(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, project: Uuid) {
    sqlx::query("SELECT set_config('app.project_id',$1,true)")
        .bind(project.to_string())
        .execute(&mut **tx)
        .await
        .unwrap();
}
async fn wait_for_lock(pool: &PgPool, holder: i32, waiter: i32) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT $1=ANY(pg_blocking_pids($2))")
                .bind(holder)
                .bind(waiter)
                .fetch_one(pool)
                .await
                .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("second emit must serialize on the first transaction's resource head");
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn realtime_positions_follow_commit_order_and_rollback_leaves_no_outbox_or_gap() {
    let f = Fixture::new().await;
    let resource = Uuid::new_v4();
    let mut first = f.pool.begin().await.unwrap();
    let first_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *first)
        .await
        .unwrap();
    let event = crate::realtime::emit(
        &mut first,
        f.project_id,
        "channel",
        resource,
        "test.first",
        json!({"body":"committed first"}),
    )
    .await
    .unwrap();
    assert_eq!(event["position"], "1");
    let pool = f.pool.clone();
    let project = f.project_id;
    let (send, receive) = tokio::sync::oneshot::channel();
    let second = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        send.send(pid).unwrap();
        let event = crate::realtime::emit(
            &mut tx,
            project,
            "channel",
            resource,
            "test.second",
            json!({"body":"committed second"}),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        event
    });
    let second_pid = receive.await.unwrap();
    wait_for_lock(&f.pool, first_pid, second_pid).await;
    let invisible: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM realtime_events WHERE project_id=$1 AND resource_id=$2",
    )
    .bind(f.project_id)
    .bind(resource)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(invisible, 0);
    first.commit().await.unwrap();
    assert_eq!(second.await.unwrap()["position"], "2");
    let mut rolled = f.pool.begin().await.unwrap();
    let abandoned = crate::realtime::emit(
        &mut rolled,
        f.project_id,
        "channel",
        resource,
        "test.rolled_back",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(abandoned["position"], "3");
    rolled.rollback().await.unwrap();
    let mut tx = f.runtime.begin().await.unwrap();
    scope(&mut tx, f.project_id).await;
    let committed = crate::realtime::emit(
        &mut tx,
        f.project_id,
        "channel",
        resource,
        "test.third",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(committed["position"], "3");
    tx.commit().await.unwrap();
    let mut tx = f.runtime.begin().await.unwrap();
    scope(&mut tx, f.project_id).await;
    let replay = crate::realtime::read_events(&mut tx, f.project_id, "channel", resource, 0, 100)
        .await
        .unwrap();
    assert_eq!(replay.head, 3);
    assert!(!replay.resync_required);
    assert_eq!(
        replay
            .events
            .iter()
            .map(|e| e["position"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["1", "2", "3"]
    );
    tx.commit().await.unwrap();
    let orphaned:i64=sqlx::query_scalar("SELECT count(*) FROM realtime_outbox o LEFT JOIN realtime_events e ON e.id=o.event_id WHERE o.project_id=$1 AND e.id IS NULL").bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(orphaned, 0);
    let rolled: i64 = sqlx::query_scalar("SELECT count(*) FROM realtime_outbox WHERE event_id=$1")
        .bind(serde_json::from_value::<Uuid>(abandoned["id"].clone()).unwrap())
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(rolled, 0);
    sqlx::query("UPDATE realtime_events SET created_at=now()-interval '8 days' WHERE project_id=$1 AND resource_id=$2 AND position<=2").bind(f.project_id).bind(resource).execute(&f.pool).await.unwrap();
    sqlx::query("SELECT realtime_prune(16)")
        .execute(&f.runtime)
        .await
        .unwrap();
    let mut tx = f.runtime.begin().await.unwrap();
    scope(&mut tx, f.project_id).await;
    let expired = crate::realtime::read_events(&mut tx, f.project_id, "channel", resource, 0, 100)
        .await
        .unwrap();
    assert!(expired.resync_required);
    assert_eq!(expired.replay_floor, 3);
    let available =
        crate::realtime::read_events(&mut tx, f.project_id, "channel", resource, 2, 100)
            .await
            .unwrap();
    assert!(!available.resync_required);
    assert_eq!(available.events.len(), 1);
    assert_eq!(available.events[0]["position"], "3");
    let future = crate::realtime::read_events(&mut tx, f.project_id, "channel", resource, 99, 100)
        .await
        .unwrap();
    assert!(future.resync_required);
    tx.commit().await.unwrap();
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn outbox_pending_scan_cannot_skip_an_earlier_created_transaction_that_commits_late() {
    let f = Fixture::new().await;
    let mut delayed = f.pool.begin().await.unwrap();
    let earlier = crate::realtime::emit(
        &mut delayed,
        f.project_id,
        "channel",
        Uuid::new_v4(),
        "test.delayed",
        json!({}),
    )
    .await
    .unwrap();
    let mut immediate = f.pool.begin().await.unwrap();
    let later = crate::realtime::emit(
        &mut immediate,
        f.project_id,
        "channel",
        Uuid::new_v4(),
        "test.immediate",
        json!({}),
    )
    .await
    .unwrap();
    immediate.commit().await.unwrap();
    let earlier_id: Uuid = serde_json::from_value(earlier["id"].clone()).unwrap();
    let later_id: Uuid = serde_json::from_value(later["id"].clone()).unwrap();
    let visible: Vec<Uuid> = sqlx::query_scalar("SELECT event_id FROM realtime_outbox_batch(128)")
        .fetch_all(&f.runtime)
        .await
        .unwrap();
    assert!(visible.contains(&later_id));
    assert!(!visible.contains(&earlier_id));
    sqlx::query("SELECT realtime_outbox_delivered($1)")
        .bind(vec![later_id])
        .execute(&f.runtime)
        .await
        .unwrap();
    delayed.commit().await.unwrap();
    let pending: Vec<Uuid> = sqlx::query_scalar("SELECT event_id FROM realtime_outbox_batch(128)")
        .fetch_all(&f.runtime)
        .await
        .unwrap();
    assert!(
        pending.contains(&earlier_id),
        "late commit must remain eligible after a later event was delivered"
    );
    assert!(!pending.contains(&later_id));
    sqlx::query("SELECT realtime_outbox_delivered($1)")
        .bind(vec![earlier_id])
        .execute(&f.runtime)
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM realtime_outbox_batch(128)")
        .fetch_one(&f.runtime)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    f.cleanup().await;
}

struct RedisScope {
    url: String,
    project: Uuid,
    cleaned: bool,
}
impl RedisScope {
    async fn clean(&mut self) -> redis::RedisResult<()> {
        let client = redis::Client::open(self.url.as_str())?;
        let mut connection = client.get_multiplexed_async_connection().await?;
        let mut cursor = 0u64;
        let mut keys = Vec::<String>::new();
        loop {
            let (next, found): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(format!("starkbot:presence:project:v3:{}:*", self.project))
                .arg("COUNT")
                .arg(100)
                .query_async(&mut connection)
                .await?;
            keys.extend(found);
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
        if !keys.is_empty() {
            let _: i64 = redis::cmd("DEL")
                .arg(keys)
                .query_async(&mut connection)
                .await?;
        }
        self.cleaned = true;
        Ok(())
    }
}
impl Drop for RedisScope {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        let mut scope = Self {
            url: self.url.clone(),
            project: self.project,
            cleaned: false,
        };
        let cleanup = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let result = tokio::time::timeout(Duration::from_secs(5), scope.clean()).await;
                if !matches!(result, Ok(Ok(()))) {
                    eprintln!("fixture Redis cleanup failed: {result:?}");
                }
                scope.cleaned = true;
            });
        });
        let _ = cleanup.join();
        self.cleaned = true;
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}
async fn serve(router: axum::Router) -> (String, Server) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("ws://{address}"), Server(handle))
}
async fn connect(base: &str, actor: &Actor) -> Socket {
    let mut request = format!("{base}/api/v2/projects/{}/realtime", actor.project_id)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", actor.key).parse().unwrap(),
    );
    connect_async(request).await.unwrap().0
}
async fn send(socket: &mut Socket, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}
async fn frame(socket: &mut Socket) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await.expect("socket ended").unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(data) => socket.send(Message::Pong(data)).await.unwrap(),
                Message::Close(close) => panic!("unexpected close: {close:?}"),
                _ => {}
            }
        }
    })
    .await
    .expect("bounded wait for real realtime frame")
}
async fn until(socket: &mut Socket, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let value = frame(socket).await;
            if value["type"] == kind {
                return value;
            }
        }
    })
    .await
    .expect("bounded wait for expected frame type")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL and live TEST_REDIS_URL; actual PostgreSQL/Redis/WebSocket consumers"]
async fn redis_realtime_replays_final_missed_hint_dedupes_lost_ack_and_closes_revoked_actor() {
    let redis_url = std::env::var("TEST_REDIS_URL").expect(
        "TEST_REDIS_URL is required for explicitly requested real Redis/WebSocket coverage",
    );
    let redis = redis::Client::open(redis_url.as_str()).unwrap();
    let mut redis_connection = redis
        .get_multiplexed_async_connection()
        .await
        .expect("live isolated Redis required");
    let pong: String = redis::cmd("PING")
        .query_async(&mut redis_connection)
        .await
        .unwrap();
    assert_eq!(pong, "PONG");
    let mut f = Fixture::new().await;
    let mut redis_scope = RedisScope {
        url: redis_url.clone(),
        project: f.project_id,
        cleaned: false,
    };
    let mut config = (*f.state.config).clone();
    config.redis_url = Some(redis_url.clone());
    f.state.config = std::sync::Arc::new(config);
    f.state.realtime = std::sync::Arc::new(crate::realtime::Hub::new(Some(redis_url.clone())));
    f.router = crate::routes(f.state.clone());
    let mut peer = f.state.clone();
    peer.realtime = std::sync::Arc::new(crate::realtime::Hub::new(Some(redis_url)));
    crate::realtime::start(f.state.clone());
    crate::realtime::start(peer.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f.state.realtime.presence_available() || !peer.realtime.presence_available() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both independent application hubs must connect to the real Redis instance");
    let created = f
        .command(
            "channel.create",
            f.project_id,
            json!({"name":"Socket channel"}),
        )
        .await;
    let channel: Uuid = serde_json::from_value(created["channel"]["id"].clone()).unwrap();
    let (base, _server) = serve(f.router.clone()).await;
    let (peer_base, _peer_server) = serve(crate::routes(peer)).await;
    let mut socket = connect(&base, &f.actor).await;
    assert_eq!(frame(&mut socket).await["type"], "hello");
    send(
        &mut socket,
        json!({"type":"subscribe","stream":"channel","resource_id":channel,"after":"0"}),
    )
    .await;
    until(&mut socket, "subscribed").await;
    let mut other = connect(&peer_base, &f.actor).await;
    frame(&mut other).await;
    send(
        &mut other,
        json!({"type":"subscribe","stream":"channel","resource_id":channel,"after":"0"}),
    )
    .await;
    until(&mut other, "subscribed").await;
    // An ephemeral message cannot use PostgreSQL replay or a process-local hub:
    // these two sockets are attached to independent application Hub instances.
    let marker = Uuid::new_v4().to_string();
    let ephemeral=tokio::time::timeout(Duration::from_secs(5),async {
        loop {
            send(&mut socket,json!({"type":"typing","stream":"channel","resource_id":channel,"data":{"marker":marker}})).await;
            match tokio::time::timeout(Duration::from_millis(400),frame(&mut other)).await {
                Ok(value) if value["type"]=="ephemeral" && value["kind"]=="typing" => break value,
                _=>{}
            }
        }
    }).await.expect("typing must cross real Redis Pub/Sub between independent hubs");
    assert_eq!(ephemeral["data"]["value"]["marker"], marker);
    let command = Uuid::new_v4();
    send(&mut socket,json!({"type":"command","id":command,"operation":"chat.send","resource_id":channel,"payload":{"body":"durable despite lost ack"}})).await;
    let result:Value=tokio::time::timeout(Duration::from_secs(5),async {
        loop {
            let receipt:Option<Value>=sqlx::query_scalar("SELECT result FROM command_receipts WHERE project_id=$1 AND actor_id=$2 AND command_id=$3")
                .bind(f.project_id).bind(f.actor.user_id).bind(command).fetch_optional(&f.pool).await.unwrap();
            if let Some(result)=receipt { break result; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("command must be durably committed before simulating the lost acknowledgement");
    // Never read the first acknowledgement. Discard the connection and its
    // unread network bytes, then recover the result through a new consumer.
    drop(socket);
    let mut socket = connect(&base, &f.actor).await;
    frame(&mut socket).await;
    send(&mut socket,json!({"type":"command","id":command,"operation":"chat.send","resource_id":channel,"payload":{"body":"durable despite lost ack"}})).await;
    assert_eq!(until(&mut socket, "ack").await["result"], result);
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM chat_messages WHERE channel_id=$1 AND body='durable despite lost ack'").bind(channel).fetch_one(&f.pool).await.unwrap();
    assert_eq!(count, 1);
    let cursor = result["message"]["position"].as_str().unwrap();
    send(
        &mut socket,
        json!({"type":"subscribe","stream":"channel","resource_id":channel,"after":cursor}),
    )
    .await;
    until(&mut socket, "subscribed").await;
    // Mark this event's outbox row delivered in its own transaction, preventing
    // every publisher from sending a hint. The final event must nevertheless
    // arrive through authoritative PostgreSQL head reconciliation.
    let mut tx = f.pool.begin().await.unwrap();
    let final_event = crate::realtime::emit(
        &mut tx,
        f.project_id,
        "channel",
        channel,
        "test.final_without_hint",
        json!({"complete":true}),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE realtime_outbox SET published_at=now() WHERE event_id=$1")
        .bind(serde_json::from_value::<Uuid>(final_event["id"].clone()).unwrap())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let arrived = until(&mut socket, "event").await;
    assert_eq!(arrived["event"]["id"], final_event["id"]);
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE id=$1")
        .bind(f.actor.key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(message) = socket.next().await {
            match message {
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(Message::Ping(data)) => {
                    let _ = socket.send(Message::Pong(data)).await;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("active revoked credential must be disconnected without another client command");
    assert_eq!(
        f.request("GET", "/channels", Some(&f.key), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    drop(socket);
    let _ = other.close(None).await;
    // Wait for server-side close handling, which removes this connection's
    // presence lease instead of falsely removing another device's lease.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while other.next().await.is_some() {}
    })
    .await;
    drop(other);
    drop(_server);
    drop(_peer_server);
    f.cleanup().await;
    redis_scope.clean().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn websocket_browser_origin_and_tenant_resource_authorization_are_real() {
    let f = Fixture::new().await;
    let foreign = f.project().await;
    let actor = f.actor(foreign, "admin", "admin").await;
    let (status, created) = f
        .command_as(
            &actor,
            Uuid::new_v4(),
            "channel.create",
            foreign,
            json!({"name":"Private"}),
        )
        .await;
    assert!(status.is_success(), "{created}");
    let channel: Uuid = serde_json::from_value(created["channel"]["id"].clone()).unwrap();
    let (base, _server) = serve(f.router.clone()).await;
    for origin in [None, Some("https://attacker.example")] {
        let mut request = format!("{base}/api/v2/projects/{}/realtime", f.project_id)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "cookie",
            format!("starkbot_session={}", f.actor.cookie)
                .parse()
                .unwrap(),
        );
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert("origin", origin.parse().unwrap());
        }
        let result = connect_async(request).await;
        assert!(
            matches!(&result,Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status()==StatusCode::FORBIDDEN),
            "browser sockets require exact configured Origin"
        );
    }
    let query = format!(
        "{base}/api/v2/projects/{}/realtime?key={}",
        f.project_id, f.key
    );
    let result = connect_async(query).await;
    assert!(
        matches!(&result,Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status()==StatusCode::UNAUTHORIZED),
        "credentials in URLs are never accepted"
    );
    let mut request = format!("{base}/api/v2/projects/{}/realtime", f.project_id)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "cookie",
        format!("starkbot_session={}", f.actor.cookie)
            .parse()
            .unwrap(),
    );
    request
        .headers_mut()
        .insert("origin", f.state.config.public_url.parse().unwrap());
    let mut browser = connect_async(request).await.unwrap().0;
    assert_eq!(frame(&mut browser).await["type"], "hello");
    send(
        &mut browser,
        json!({"type":"subscribe","stream":"project","resource_id":f.project_id,"after":"0"}),
    )
    .await;
    let subscribed = until(&mut browser, "subscribed").await;
    assert_eq!(subscribed["stream"], "project");
    assert_eq!(subscribed["resource_id"], json!(f.project_id));
    send(
        &mut browser,
        json!({"type":"subscribe","stream":"channel","resource_id":channel,"after":"0"}),
    )
    .await;
    let denied = until(&mut browser, "error").await;
    assert_eq!(denied["error"]["code"], "not_found");
    let _ = browser.close(None).await;
    drop(browser);
    drop(_server);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn websocket_small_move_of_large_multibyte_note_acknowledges_and_retries_once() {
    let f = Fixture::new().await;
    let created = f
        .command(
            "board.create",
            f.project_id,
            json!({"name":"Large note acknowledgement"}),
        )
        .await;
    let board: Uuid = serde_json::from_value(created["board"]["id"].clone()).unwrap();
    let body = "é".repeat(45_000);
    let created = f
        .command(
            "note.create",
            board,
            json!({"title":"Large unicode note","body":body}),
        )
        .await;
    let note: Uuid = serde_json::from_value(created["note"]["id"].clone()).unwrap();
    let (base, _server) = serve(f.router.clone()).await;
    let mut socket = connect(&base, &f.actor).await;
    assert_eq!(frame(&mut socket).await["type"], "hello");
    let command = Uuid::new_v4();
    let frame_body = json!({"type":"command","id":command,"operation":"note.move","resource_id":board,
        "payload":{"note_id":note,"expected_placement_version":1,"x":120,"y":240}});
    send(&mut socket, frame_body.clone()).await;
    let first = until(&mut socket, "ack").await;
    assert_eq!(first["id"], json!(command));
    assert_eq!(first["result"]["note"]["placement_version"], 2);
    send(&mut socket, frame_body.clone()).await;
    assert_eq!(
        until(&mut socket, "ack").await,
        first,
        "lost acknowledgement retry must remain deliverable and byte-equivalent as JSON"
    );
    let _ = socket.close(None).await;
    let mut reconnected = connect(&base, &f.actor).await;
    assert_eq!(frame(&mut reconnected).await["type"], "hello");
    send(&mut reconnected, frame_body).await;
    assert_eq!(
        until(&mut reconnected, "ack").await,
        first,
        "reconnect must recover the committed receipt instead of repeating the move"
    );
    let stored: (String, f64, f64, i64) =
        sqlx::query_as("SELECT body,x,y,placement_version FROM notes WHERE id=$1")
            .bind(note)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, (body, 120.0, 240.0, 2));
    let moves:i64=sqlx::query_scalar("SELECT count(*) FROM realtime_events WHERE project_id=$1 AND resource_id=$2 AND kind='board.note_moved'").bind(f.project_id).bind(board).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        moves, 1,
        "acknowledgement retry must not append a second durable move event"
    );
    let _ = reconnected.close(None).await;
    drop(reconnected);
    drop(_server);
    f.cleanup().await;
}
