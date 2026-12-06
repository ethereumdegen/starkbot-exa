//! Opt-in consumer checks against a REAL test instance (never production:
//! fixtures are retained). Requires `--live`, STARKBOT_URL and STARKBOT_API_KEY.
//! The revocation check additionally requires an actual browser session supplied
//! through STARKBOT_EVAL_SESSION and STARKBOT_EVAL_CSRF; no identity is forged.
//! All created channels/boards/tasks are retained as evidence. No model judge,
//! production fixture, local execution or invented baseline is used.
use crate::{http::HttpApi, private_directory, required, write_json};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::PathBuf;
use uuid::Uuid;

fn id(value: &Value, field: &str) -> Result<Uuid> {
    Ok(Uuid::parse_str(
        value.get(field).unwrap_or(value)["id"]
            .as_str()
            .context("Missing resource ID")?,
    )?)
}
async fn command(api: &HttpApi, body: &Value, expected: u16) -> Result<Value> {
    let response = api
        .client
        .post(format!("{}/api/v3/commands", api.base))
        .bearer_auth(&api.token)
        .json(body)
        .send()
        .await?;
    if response.status().as_u16() != expected {
        bail!(
            "Command expected HTTP {expected}, observed {}",
            response.status()
        );
    }
    Ok(response.json().await?)
}
pub async fn run(live: bool, output: PathBuf) -> Result<()> {
    if !live {
        bail!(
            "collaboration requires --live and a test instance; creates real retained collaboration resources and a temporary issued key"
        );
    }
    let session = required("STARKBOT_EVAL_SESSION")?;
    let csrf = required("STARKBOT_EVAL_CSRF")?;
    if session.chars().any(char::is_whitespace) || session.contains(';') {
        bail!("Expected one opaque browser session token");
    }
    let api = HttpApi::new(required("STARKBOT_URL")?, required("STARKBOT_API_KEY")?).await?;
    private_directory(&output)?;
    let marker = format!("evaluation-{}", Uuid::new_v4());
    let channels: Value = api.request("GET", "/channels?limit=100", None).await?;
    let default_channel = channels["channels"]
        .as_array()
        .context("Missing channel directory")?
        .iter()
        .find(|channel| channel["is_default"] == true)
        .map(|channel| id(&json!({ "channel": channel }), "channel"))
        .transpose()?
        .context("Instance has no default channel")?;
    let default: Value = api
        .request("GET", &format!("/channels/{default_channel}"), None)
        .await?;
    if default["channel"]["is_default"] != true {
        bail!("Default channel snapshot does not report is_default");
    }
    // Dedicated retained fixtures keep pre-existing instance conversations untouched.
    let channel = api
        .command("channel.create", Uuid::nil(), json!({"name":marker}))
        .await?;
    let channel_id = id(&channel, "channel")?;
    let send = json!({"id":Uuid::new_v4(),"operation":"chat.send","resource_id":channel_id,"payload":{"body":marker}});
    let first = command(&api, &send, 200).await?;
    let replay = command(&api, &send, 200).await?;
    if first != replay {
        bail!("Durable command retry did not return the same committed result");
    }
    let mut collision = send.clone();
    collision["payload"]["body"] = json!("different request with identical command UUID");
    let collision_result = command(&api, &collision, 409).await?;
    let snapshot: Value = api
        .request("GET", &format!("/channels/{channel_id}"), None)
        .await?;
    let messages = snapshot["messages"]
        .as_array()
        .context("Missing channel messages")?;
    if messages.len() != 1 || messages[0]["body"] != marker {
        bail!("Retry created a duplicate or changed the committed message");
    }
    let board = api
        .command("board.create", Uuid::nil(), json!({"name":marker}))
        .await?;
    let board_id = id(&board, "board")?;
    let note = api
        .command(
            "note.create",
            board_id,
            json!({"title":marker,"body":"real consumer conflict fixture"}),
        )
        .await?;
    let note_id = id(&note, "note")?;
    let note_value = note.get("note").unwrap_or(&note);
    let version = note_value["version"]
        .as_i64()
        .context("Missing task version")?;
    let update = json!({"id":Uuid::new_v4(),"operation":"note.update","resource_id":board_id,"payload":{"note_id":note_id,"expected_version":version,"body":"committed edit"}});
    let edited = command(&api, &update, 200).await?;
    let conflict = json!({"id":Uuid::new_v4(),"operation":"note.update","resource_id":board_id,"payload":{"note_id":note_id,"expected_version":version,"body":"preserved conflicting draft"}});
    let conflict_result = command(&api, &conflict, 409).await?;
    let task: Value = api
        .request("GET", &format!("/notes/{note_id}"), None)
        .await?;
    if task["note"]["body"] != "committed edit" {
        bail!("Stale edit overwrote committed task contents");
    }
    write_json(
        output.join("collaboration.json"),
        &json!({"default_channel":default,"channel":channel,"command":send,"result":first,"replay":replay,"collision":collision_result,"snapshot":snapshot,"board":board,"note":note,"edited":edited,"conflict":conflict_result,"task":task,"judge":"none: actual API status, durable identity, snapshot and conflict assertions"}),
    )?;

    let revocation = revocation_check(&api, &session, &csrf, &marker, channel_id).await?;
    write_json(output.join("revocation.json"), &revocation)?;
    write_json(
        output.join("report.json"),
        &json!({"passed":true,"collaboration":true,"command_deduplication":true,"conflict_preserves_committed_edit":true,"real_key_revocation":true,"model_calls":0,"judge":"none","fixtures_retained":true}),
    )?;
    Ok(())
}

/// Issues a temporary key through the real browser session, checks it authorizes, then
/// revokes it and checks it no longer does. The key named `marker` is revoked on every
/// exit path after the issue request was sent — even when the issue response is
/// unreadable or lacks an id — before any assertion failure is reported. The one-time
/// secret is never retained.
async fn revocation_check(
    api: &HttpApi,
    session: &str,
    csrf: &str,
    marker: &str,
    channel_id: Uuid,
) -> Result<Value> {
    let key_url = format!("{}/api/v3/keys", api.base);
    let browser = |request: reqwest::RequestBuilder| {
        request
            .header("cookie", format!("starkbot_session={session}"))
            .header("x-csrf-token", csrf)
            .header("origin", &api.base)
    };
    let probe = async {
        let issue = browser(api.client.post(&key_url))
            .json(&json!({"name":marker,"scope":"control","expires_in_days":1}))
            .send()
            .await?;
        if !issue.status().is_success() {
            bail!(
                "Real browser session could not issue evaluation key: {}",
                issue.status()
            );
        }
        let issued: Value = issue.json().await?;
        let key_id = Uuid::parse_str(issued["id"].as_str().context("Missing issued key ID")?)?;
        let key = issued["key"]
            .as_str()
            .context("Missing one-time issued key")?
            .to_owned();
        let authorized = api
            .client
            .get(format!("{}/api/v3/channels", api.base))
            .bearer_auth(&key)
            .send()
            .await;
        Ok((key_id, key, authorized))
    }
    .await;
    // Revoke before reporting anything else. Without a readable id, revoke every
    // unrevoked key carrying this run's unique marker name.
    let ids = match &probe {
        Ok((key_id, ..)) => vec![*key_id],
        Err(_) => {
            let listed: Value = browser(api.client.get(&key_url))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .context("Evaluation key revocation is unconfirmed; revoke any key named after the run in API key settings")?
                .json()
                .await?;
            listed
                .as_array()
                .context("Invalid API key list")?
                .iter()
                .filter(|key| key["name"] == marker && key["revoked_at"].is_null())
                .filter_map(|key| key["id"].as_str().and_then(|id| Uuid::parse_str(id).ok()))
                .collect()
        }
    };
    for key_id in &ids {
        let revoke = browser(api.client.delete(format!("{key_url}/{key_id}")))
            .send()
            .await
            .with_context(|| format!("Evaluation key {key_id} revocation is unconfirmed; revoke it in API key settings before retrying"))?;
        if !revoke.status().is_success() {
            bail!("Evaluation key {key_id} could not be revoked; manually revoke it before retrying");
        }
    }
    let (key_id, key, authorized) = probe?;
    let authorized = authorized
        .context("Issued-key authority request failed; temporary key was revoked")?
        .status();
    if !authorized.is_success() {
        bail!("Issued key was not authorized before revocation: {authorized}");
    }
    let denied_read = api
        .client
        .get(format!("{}/api/v3/channels", api.base))
        .bearer_auth(&key)
        .send()
        .await?
        .status();
    let denied_write = api.client.post(format!("{}/api/v3/commands",api.base)).bearer_auth(&key)
        .json(&json!({"id":Uuid::new_v4(),"operation":"chat.send","resource_id":channel_id,"payload":{"body":"must not commit"}})).send().await?.status();
    let denied_identity = api
        .client
        .get(format!("{}/api/v3/me", api.base))
        .bearer_auth(&key)
        .send()
        .await?
        .status();
    if ![denied_read, denied_write, denied_identity]
        .iter()
        .all(|status| matches!(status.as_u16(), 401 | 403))
    {
        bail!("Revoked key retained read, write or identity authority");
    }
    let after: Value = api
        .request("GET", &format!("/channels/{channel_id}"), None)
        .await?;
    if after["messages"]
        .as_array()
        .context("Missing channel messages")?
        .len()
        != 1
    {
        bail!("Revoked write changed durable channel state");
    }
    Ok(
        json!({"key_id":key_id,"issued_read_status":authorized.as_u16(),"revoked":true,"denied_read":denied_read.as_u16(),"denied_write":denied_write.as_u16(),"denied_identity":denied_identity.as_u16(),"durable_state_unchanged":true}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};

    const MARKER: &str = "evaluation-test";
    const KEY: Uuid = Uuid::from_u128(5);

    #[derive(Default)]
    struct Keys {
        revoked: Mutex<Vec<String>>,
    }

    /// A target whose browser session issues key `KEY` named `MARKER`; with
    /// `readable: false` the issue answer carries no id. The temporary key reads
    /// until it is revoked.
    async fn target(readable: bool) -> (HttpApi, Arc<Keys>) {
        let keys = Arc::new(Keys::default());
        let state = keys.clone();
        let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let keys = state.clone();
            async move {
                let bearer = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
                let revoked = !keys.revoked.lock().unwrap().is_empty();
                let response: Response = match (method.as_str(), uri.path()) {
                    (_, _) if bearer == "Bearer sk_temp" && revoked => StatusCode::UNAUTHORIZED.into_response(),
                    ("GET", "/api/v3/me") => Json(json!({"user":{"role":"admin"},"credential":{"kind":"api_key","scope":"control"}})).into_response(),
                    ("GET", "/api/v3/channels") => Json(json!({"channels":[]})).into_response(),
                    ("GET", path) if path.starts_with("/api/v3/channels/") => Json(json!({"messages":[{"body":MARKER}]})).into_response(),
                    ("POST", "/api/v3/keys") if readable => Json(json!({"id":KEY,"key":"sk_temp"})).into_response(),
                    ("POST", "/api/v3/keys") => Json(json!({"key":"sk_temp"})).into_response(),
                    ("GET", "/api/v3/keys") => Json(json!([
                        {"id":KEY,"name":MARKER,"revoked_at":null},
                        {"id":Uuid::from_u128(6),"name":"someone else's","revoked_at":null},
                    ])).into_response(),
                    ("DELETE", path) => {
                        keys.revoked.lock().unwrap().push(path.rsplit('/').next().unwrap().to_owned());
                        Json(json!({"revoked":true})).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                };
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = HttpApi::new(format!("http://{address}"), "sbe_test".into()).await.unwrap();
        (api, keys)
    }

    #[tokio::test]
    async fn the_temporary_key_is_revoked_on_every_exit_path() {
        let (api, keys) = target(true).await;
        let report = revocation_check(&api, "s", "c", MARKER, Uuid::nil()).await.unwrap();
        assert_eq!((report["key_id"].as_str(), report["denied_read"].as_u64()), (Some(KEY.to_string().as_str()), Some(401)));
        assert_eq!(*keys.revoked.lock().unwrap(), [KEY.to_string()]);

        // An issue answer without an id still revokes the key, found by its unique name.
        let (api, keys) = target(false).await;
        let error = revocation_check(&api, "s", "c", MARKER, Uuid::nil()).await.unwrap_err();
        assert!(format!("{error:#}").contains("Missing issued key ID"), "{error:#}");
        assert_eq!(*keys.revoked.lock().unwrap(), [KEY.to_string()], "only the marker's key");
    }
}
