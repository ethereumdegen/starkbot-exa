//! Opt-in consumer checks against a REAL isolated organization. Requires
//! STARKBOT_URL, STARKBOT_ORG_ID, STARKBOT_API_KEY, and
//! STARKBOT_EVAL_ISOLATED_ORG equal to that organization UUID. The revocation
//! check additionally requires an actual owner/admin browser session supplied
//! through STARKBOT_EVAL_SESSION and STARKBOT_EVAL_CSRF; no identity is forged.
//! All created projects/channels/boards/tasks are retained as evidence. No model judge,
//! production fixture, local execution or invented passing baseline is used.
use crate::{adapter::HttpApi, private_directory, required, write_json};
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
        .post(format!("{}/api/v2/orgs/{}/commands", api.base, api.org_id))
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
            "organization requires --live and an explicitly isolated test organization; creates real retained collaboration resources and a temporary issued key"
        );
    }
    let org = Uuid::parse_str(&required("STARKBOT_ORG_ID")?)?;
    if required("STARKBOT_EVAL_ISOLATED_ORG")? != org.to_string() {
        bail!(
            "STARKBOT_EVAL_ISOLATED_ORG must equal STARKBOT_ORG_ID; never use a production organization"
        );
    }
    let session = required("STARKBOT_EVAL_SESSION")?;
    let csrf = required("STARKBOT_EVAL_CSRF")?;
    if session.chars().any(char::is_whitespace) || session.contains(';') {
        bail!("Expected one opaque browser session token");
    }
    let api = HttpApi::new(
        required("STARKBOT_URL")?,
        required("STARKBOT_API_KEY")?,
        org,
    )
    .await?;
    private_directory(&output)?;
    let marker = format!("evaluation-{}", Uuid::new_v4());
    let project: Value = api
        .request("POST", "/projects", Some(json!({"name":marker})))
        .await?;
    let project_id = id(&project, "project")?;
    let project_value = project.get("project").unwrap_or(&project);
    let channel_id = Uuid::parse_str(
        project_value["channel_id"]
            .as_str()
            .context("Project has no generated channel")?,
    )?;
    let channel: Value = api
        .request("GET", &format!("/channels/{channel_id}"), None)
        .await?;
    let channel_value = channel.get("channel").unwrap_or(&channel);
    if channel_value["name"] != marker
        || channel_value["project_id"].as_str() != Some(project_id.to_string().as_str())
    {
        bail!("Project creation did not produce its exact-name, project-bound channel");
    }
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
        .command(
            "board.create",
            org,
            json!({"name":marker,"project_id":project_id}),
        )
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
        &json!({"org_id":org,"project":project,"channel":channel,"command":send,"result":first,"replay":replay,"collision":collision_result,"snapshot":snapshot,"board":board,"note":note,"edited":edited,"conflict":conflict_result,"task":task,"judge":"none: actual API status, durable identity, snapshot and conflict assertions"}),
    )?;

    // Only a real admin cookie can issue/revoke a key. Revoke before reporting
    // any subsequent assertion failure; never retain the one-time secret.
    let key_url = format!("{}/api/v2/orgs/{org}/keys", api.base);
    let issue = api
        .client
        .post(&key_url)
        .header("cookie", format!("starkbot_session={session}"))
        .header("x-csrf-token", &csrf)
        .json(&json!({"name":marker,"scope":"control","expires_in_days":1}))
        .send()
        .await?;
    if !issue.status().is_success() {
        bail!(
            "Real admin session could not issue evaluation key: {}",
            issue.status()
        );
    }
    let issued: Value = issue.json().await?;
    let key_id = Uuid::parse_str(issued["id"].as_str().context("Missing issued key ID")?)?;
    let key = issued["key"]
        .as_str()
        .context("Missing one-time issued key")?;
    let authorized = api
        .client
        .get(format!("{}/api/v2/orgs/{org}/channels", api.base))
        .bearer_auth(key)
        .send()
        .await;
    let revoke = api.client.delete(format!("{key_url}/{key_id}"))
        .header("cookie",format!("starkbot_session={session}"))
        .header("x-csrf-token",&csrf).send().await.with_context(|| format!("Evaluation key {key_id} revocation is unconfirmed; revoke it in organization settings before retrying"))?;
    if !revoke.status().is_success() {
        bail!("Evaluation key {key_id} could not be revoked; manually revoke it before retrying");
    }
    let authorized = authorized
        .context("Issued-key authority request failed; temporary key was revoked")?
        .status();
    if !authorized.is_success() {
        bail!("Issued key was not authorized before revocation: {authorized}");
    }
    let denied_read = api
        .client
        .get(format!("{}/api/v2/orgs/{org}/channels", api.base))
        .bearer_auth(key)
        .send()
        .await?
        .status();
    let denied_write = api.client.post(format!("{}/api/v2/orgs/{org}/commands",api.base)).bearer_auth(key)
        .json(&json!({"id":Uuid::new_v4(),"operation":"chat.send","resource_id":channel_id,"payload":{"body":"must not commit"}})).send().await?.status();
    let denied_identity = api
        .client
        .get(format!("{}/api/v2/me", api.base))
        .bearer_auth(key)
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
    write_json(
        output.join("revocation.json"),
        &json!({"org_id":org,"key_id":key_id,"issued_read_status":authorized.as_u16(),"revoked":true,"denied_read":denied_read.as_u16(),"denied_write":denied_write.as_u16(),"denied_identity":denied_identity.as_u16(),"durable_state_unchanged":true}),
    )?;
    write_json(
        output.join("report.json"),
        &json!({"passed":true,"org_id":org,"project_id":project_id,"collaboration":true,"command_deduplication":true,"conflict_preserves_committed_edit":true,"real_key_revocation":true,"model_calls":0,"judge":"none","fixtures_retained":true}),
    )?;
    Ok(())
}
