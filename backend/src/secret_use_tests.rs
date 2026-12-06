//! Secrets Store use by bots against the loopback Buildr simulator: `secrets_list` names
//! only granted entries; shell calls with `secrets` need an exact approval naming them
//! (never policy, auto mode or plan mode); the approved dispatch sends the decrypted value
//! only as Buildr `env`, audits it, and the run redacts it everywhere it writes.
use crate::{
    auth_tests::{Auth, Browser},
    db::{self, RowExt},
    exec_tests::{Exec, act, call, completed, result},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{Column, Row};
use starkbot_agent::{AgentConfig, Runtime, ToolAction};
use starkbot_core::{Policy, ToolResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const DEPLOY: &str = "dpl_tok_7f3a91c2e8b44d05";
const OTHER: &str = "other-secret-value-55";

impl Exec {
    /// Stores `name` = `value` in `browser`'s vault through the API; returns its id.
    async fn store_secret(&self, browser: &Browser, name: &str, value: &str) -> Uuid {
        let created = self.ok("POST", "/api/v3/secrets", Auth::Browser(browser), Some(json!({"name":name,"value":value})), StatusCode::CREATED).await;
        created["id"].as_str().unwrap().parse().unwrap()
    }
    /// Grants `browser`'s vault to the fixture bot with `scope`.
    async fn grant(&self, browser: &Browser, scope: &str) {
        self.ok("PUT", &format!("/api/v3/bots/{}/secrets/grant", self.bot), Auth::Browser(browser), Some(json!({"scope":scope})), StatusCode::OK).await;
    }
    /// The bodies the simulator received on `POST …/<suffix>`.
    fn sent(&self, suffix: &str) -> Vec<Value> {
        self.fake.requests_to("POST", suffix)
    }
    /// Every `table.column` of the database holding text that contains `needle`.
    async fn stored_anywhere(&self, needle: &str) -> Vec<String> {
        let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
            .fetch_all(&self.f.state.db.reader).await.unwrap();
        let mut found = Vec::new();
        for table in tables {
            let Ok(rows) = sqlx::query(&format!("SELECT * FROM \"{table}\"")).fetch_all(&self.f.state.db.reader).await else { continue };
            for row in rows {
                for column in row.columns() {
                    if let Ok(Some(text)) = row.try_get::<Option<String>, _>(column.ordinal())
                        && text.contains(needle)
                    {
                        found.push(format!("{table}.{}", column.name()));
                    }
                }
            }
        }
        found
    }
}

/// Turns auto mode on as `by`'s standing approval (as the session API does).
async fn auto_mode(x: &Exec, session: Uuid) {
    let by = &x.principal;
    sqlx::query("UPDATE sessions SET auto_approve=1,auto_approved_by=$2,auto_approver_user_version=$3,auto_approver_credential_id=$4,auto_approver_credential_kind=$5 WHERE id=$1")
        .bind(db::id(session)).bind(db::id(by.user_id)).bind(by.user_version).bind(db::id(by.credential_id)).bind(by.credential_kind.clone())
        .execute(&x.f.state.db.writer).await.unwrap();
}

fn listed(result: &Value) -> Vec<(String, bool)> {
    result["secrets"].as_array().unwrap().iter().map(|s| (s["name"].as_str().unwrap().to_owned(), s["usable"].as_bool().unwrap())).collect()
}

#[tokio::test]
async fn secrets_list_names_only_the_bots_granted_entries_and_never_values() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, _) = x.runtime(session).await;
    let deploy = x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    x.store_secret(&x.admin, "my api key", "spaced-name-value").await;
    let (member, member_principal) = x.member("member@example.com").await;
    x.store_secret(&member, "OTHER_TOKEN", OTHER).await;

    // Nothing is granted yet.
    let empty = result(act(&runtime, &call("l1", "secrets_list", json!({}))).await);
    assert!(!empty.is_error && listed(&empty.content).is_empty(), "{}", empty.content);
    // A metadata grant shows names, not usable; a use grant makes valid names usable.
    x.grant(&x.admin, "metadata").await;
    let metadata = result(act(&runtime, &call("l2", "secrets_list", json!({}))).await);
    assert_eq!(listed(&metadata.content), [("DEPLOY_TOKEN".into(), false), ("my api key".into(), false)]);
    x.grant(&x.admin, "use").await;
    x.exec("UPDATE secret_entries SET metadata=$2 WHERE id=$1", &[&deploy.to_string(), r#"{"description":"Deploys the staging app"}"#]).await;
    let usable = result(act(&runtime, &call("l3", "secrets_list", json!({}))).await);
    assert_eq!(listed(&usable.content), [("DEPLOY_TOKEN".into(), true), ("my api key".into(), false)], "the member's vault is not granted");
    let secrets = usable.content["secrets"].as_array().unwrap();
    assert_eq!(secrets[0]["description"], "Deploys the staging app");
    assert!(secrets[1]["reason"].as_str().unwrap().contains("environment variable"), "{}", secrets[1]);
    let shown = usable.content.to_string();
    assert!(!shown.contains(DEPLOY) && !shown.contains(OTHER) && !shown.contains("spaced-name-value"), "{shown}");
    // A grant whose owner is disabled, or that expired, no longer reaches the bot.
    let member_id = member_principal.user_id.to_string();
    x.exec("INSERT INTO bot_secret_grants(id,vault_id,bot_id,scope,granted_by,created_at) SELECT $1,id,$2,'use',$3,$4 FROM secret_vaults WHERE owner_user_id=$3",
        &[&Uuid::new_v4().to_string(), &x.bot.to_string(), &member_id, &db::ts(db::now())]).await;
    let names = |result: ToolResult| listed(&result.content).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
    assert_eq!(names(result(act(&runtime, &call("l4", "secrets_list", json!({}))).await)), ["DEPLOY_TOKEN", "OTHER_TOKEN", "my api key"]);
    x.exec("UPDATE users SET disabled_at=$2 WHERE id=$1", &[&member_id, &db::ts(db::now())]).await;
    assert_eq!(names(result(act(&runtime, &call("l5", "secrets_list", json!({}))).await)), ["DEPLOY_TOKEN", "my api key"]);
    x.exec("UPDATE bot_secret_grants SET expires_at='2000-01-01T00:00:00.000000Z'", &[]).await;
    assert!(names(result(act(&runtime, &call("l6", "secrets_list", json!({}))).await)).is_empty());
}

#[tokio::test]
async fn shell_with_secrets_needs_an_exact_approval_even_under_auto_mode_and_injects_only_granted_values() {
    let x = Exec::new().await;
    // The most permissive setting: the instance and session allow shell, auto mode is on.
    x.set_policy(Policy::requested()).await;
    let session = x.bound_session().await;
    auto_mode(&x, session).await;
    let (runtime, run) = x.runtime(session).await;
    let secret = x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    let (member, _) = x.member("member@example.com").await;
    x.store_secret(&member, "OTHER_TOKEN", OTHER).await;
    x.grant(&x.admin, "use").await;

    // Without secrets, auto mode runs shell at once.
    assert!(!result(act(&runtime, &call("plain", "bash", json!({"repo":"app","cmd":"true"}))).await).is_error);
    // A secret that is not granted (or does not exist) is refused before any approval.
    for (id, name) in [("ungranted", "OTHER_TOKEN"), ("missing", "NO_SUCH_TOKEN")] {
        let refused = result(act(&runtime, &call(id, "bash", json!({"repo":"app","cmd":"true","secrets":[name]}))).await);
        assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("not granted"), "{}", refused.content);
    }
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    assert!(x.sent("/exec").iter().all(|body| body.get("env").is_none()));

    // A granted secret pauses for an exact approval naming it, despite policy and auto mode.
    let bash = call("with-secret", "bash", json!({"repo":"app","cmd":"printf '%s' \"$DEPLOY_TOKEN\" > seen.txt; echo deployed with $DEPLOY_TOKEN","secrets":["DEPLOY_TOKEN"]}));
    match act(&runtime, &bash).await {
        ToolAction::AwaitingInput(reason) => assert!(reason.contains("secrets DEPLOY_TOKEN"), "{reason}"),
        ToolAction::Completed(result) => panic!("ran without approval: {}", result.content),
    }
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='tool_auto_approved' AND json_extract(data,'$.tool_call_id')='with-secret'", run).await, 0);
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='with-secret'", run).await;
    assert_eq!(binding["secrets"], json!([{"name":"DEPLOY_TOKEN","secret_id":secret,"key_version":1}]));
    let requested = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='approval_requested'", run).await;
    assert_eq!(requested["secrets"], json!(["DEPLOY_TOKEN"]));
    // The approvals API shows the names to the reviewer, never the value.
    let listed = x.ok("GET", &format!("/api/v3/bots/{}/runs/{run}/approvals", x.bot), Auth::Browser(&x.admin), None, StatusCode::OK).await;
    assert_eq!(listed[0]["binding"]["secrets"][0]["name"], "DEPLOY_TOKEN");
    // …and who must approve: the vault owner's id, name and email (not in the digest).
    let owner = &listed[0]["binding"]["secrets"][0]["owner"];
    assert_eq!(owner["user_id"], json!(x.principal.user_id), "{owner}");
    assert!(owner["email"].as_str().unwrap().contains('@') && owner.get("name").is_some(), "{owner}");
    assert!(!x.fake.dir("app").join("seen.txt").exists(), "nothing runs before approval");

    x.resolve(run, "with-secret", true, None, &x.principal).await;
    let ran = result(act(&runtime, &bash).await);
    assert!(!ran.is_error, "{}", ran.content);
    // The command saw the value; Buildr received it only as env; the model sees none of it.
    assert_eq!(std::fs::read_to_string(x.fake.dir("app").join("seen.txt")).unwrap(), DEPLOY);
    let sent = x.sent("/exec").into_iter().find(|body| body.get("env").is_some()).unwrap();
    assert_eq!(sent["env"], json!({"DEPLOY_TOKEN":DEPLOY}));
    assert!(!sent["cmd"].as_str().unwrap().contains(DEPLOY));
    let shown = serde_json::to_string(&ran).unwrap();
    assert!(!shown.contains(DEPLOY) && shown.contains("deployed with [redacted:DEPLOY_TOKEN]"), "{shown}");
    // One audit row: secret, bot, run, tool call, approval and approver, time.
    let audit = sqlx::query("SELECT * FROM secret_access_audit WHERE run_id=$1").bind(db::id(run)).fetch_all(&x.f.state.db.reader).await.unwrap();
    assert_eq!(audit.len(), 1);
    let approval: Uuid = sqlx::query_scalar::<_, String>("SELECT id FROM approvals WHERE run_id=$1 AND call_id='with-secret'").bind(db::id(run))
        .fetch_one(&x.f.state.db.reader).await.unwrap().parse().unwrap();
    let row = &audit[0];
    assert_eq!(
        (row.opt_uuid("secret_id").unwrap(), row.opt_uuid("bot_id").unwrap(), row.opt_uuid("user_id").unwrap(), row.try_get::<String, _>("operation").unwrap()),
        (Some(secret), Some(x.bot), Some(x.principal.user_id), "use".to_owned())
    );
    assert_eq!((row.try_get::<String, _>("call_id").unwrap(), row.opt_uuid("approval_id").unwrap()), ("with-secret".to_owned(), Some(approval)));
    assert!(row.time("created_at").unwrap() <= db::now());
    // A completed call replays without a second injection or audit.
    assert!(!result(act(&runtime, &bash).await).is_error);
    assert_eq!(audit.len() as i64, x.count("SELECT count(*) FROM secret_access_audit WHERE run_id=$1", run).await);

    // Replacing the secret after the request invalidates the approval: nothing runs.
    let again = call("replaced", "bash", json!({"repo":"app","cmd":"echo again > again.txt","secrets":["DEPLOY_TOKEN"]}));
    assert!(matches!(act(&runtime, &again).await, ToolAction::AwaitingInput(_)));
    x.ok("PUT", &format!("/api/v3/secrets/{secret}"), Auth::Browser(&x.admin), Some(json!({"name":"DEPLOY_TOKEN","value":"dpl_tok_rotated_000000"})), StatusCode::OK).await;
    x.resolve(run, "replaced", true, None, &x.principal).await;
    let expired = result(act(&runtime, &again).await);
    assert!(expired.is_error && expired.content["error"].as_str().unwrap().contains("expired"), "{}", expired.content);
    assert!(!x.fake.dir("app").join("again.txt").exists());

    // Malformed or reserved names are refused with the arguments.
    for bad in [json!(["PATH"]), json!(["deploy token"])] {
        let refused = result(act(&runtime, &call("bad", "bash", json!({"repo":"app","cmd":"true","secrets":bad}))).await);
        assert!(refused.is_error, "{}", refused.content);
    }
    // Plan mode can never use secrets, not even by asking.
    let planning = x.session(Policy::requested()).await;
    x.exec("UPDATE sessions SET mode='plan' WHERE id=$1", &[&planning.to_string()]).await;
    let (plan_runtime, plan_run) = x.runtime(planning).await;
    let refused = result(act(&plan_runtime, &call("p1", "bash", json!({"cmd":"true","secrets":["DEPLOY_TOKEN"]}))).await);
    assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("Plan mode cannot use secrets"), "{}", refused.content);
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", plan_run).await, 0);
}

/// A loopback OpenAI Responses endpoint that answers every request with `text`.
async fn provider_reply(text: &str) -> (String, tokio::task::JoinHandle<()>) {
    let output = json!([{"type":"message","id":"reply","role":"assistant","content":[{"type":"output_text","text":text}]}]);
    let completion = json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":1,"output_tokens":1}}});
    let router = axum::Router::new().route(
        "/responses",
        axum::routing::post(move || {
            let completion = completion.clone();
            async move { ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], format!("data: {completion}\n\n")) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (origin, tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }))
}

#[tokio::test]
async fn an_echoed_secret_is_redacted_from_results_events_the_transcript_and_a_resumed_run() {
    let x = Exec::new().await;
    // A Buildr that fails to redact: the runtime's own redaction must still hold.
    x.fake.state.lock().unwrap().leak_env = true;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    x.grant(&x.admin, "use").await;
    let echo = call("echo", "bash", json!({"repo":"app","cmd":"echo leaked=$DEPLOY_TOKEN","secrets":["DEPLOY_TOKEN"]}));
    assert!(matches!(act(&runtime, &echo).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "echo", true, None, &x.principal).await;
    let ran = result(act(&runtime, &echo).await);
    let shown = serde_json::to_string(&ran).unwrap();
    assert!(shown.contains("leaked=[redacted:DEPLOY_TOKEN]") && !shown.contains(DEPLOY), "{shown}");

    // The model echoes it back: the stored transcript and context are redacted too.
    let (origin, server) = provider_reply(&format!("The token is {DEPLOY} as requested")).await;
    let mut provider = runtime.config().provider("openai", "test-model").unwrap();
    provider.base_url = origin;
    let config = AgentConfig { provider, instructions: "Answer.".into(), max_turns: 2, context_bytes: 262_144 };
    let outcome = starkbot_agent::run(&config, &runtime, &[], &CancellationToken::new()).await.unwrap();
    server.abort();
    runtime.flush_text().await.unwrap();
    let saved = x.value("SELECT message FROM messages WHERE run_id=$1 AND json_extract(message,'$.role')='assistant' ORDER BY id DESC LIMIT 1", run).await;
    assert!(saved["text"].as_str().unwrap().contains("The token is [redacted:DEPLOY_TOKEN]"), "{saved}");
    // A resumed run (a new runtime of the same run, as after an approval or restart)
    // reloads the injected value into its redaction set.
    let resumed = x.runtime_for(session, runtime.fence.clone()).await;
    assert!(resumed.config().named_secrets.iter().any(|(name, known)| name == "DEPLOY_TOKEN" && known == DEPLOY));
    resumed.emit("text_delta", json!({"text":format!("again {DEPLOY} here ")})).await.unwrap();
    resumed.flush_text().await.unwrap();
    // The worker stores the final text with the run's redaction set.
    let mut finishing = x.f.state.clone();
    finishing.config = resumed.config();
    crate::scheduler::finish(&finishing, session, &resumed.fence, Ok(outcome), false).await.unwrap();
    assert!(x.value("SELECT final_text FROM runs WHERE id=$1", run).await.as_str().unwrap().contains("The token is [redacted:DEPLOY_TOKEN]"));
    // Every run of the bot carries the granted value.
    let other = x.session(Policy::requested()).await;
    let (sibling, _) = x.runtime(other).await;
    assert!(sibling.config().named_secrets.iter().any(|(_, known)| known == DEPLOY), "the bot's other runs redact it too");

    // The value is nowhere in the database: results, events, messages, context, runs.
    assert_eq!(x.stored_anywhere(DEPLOY).await, Vec::<String>::new());
}

#[tokio::test]
async fn only_the_vault_owner_in_a_browser_can_approve_a_secret_use_and_dispatch_rechecks_it() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    x.grant(&x.admin, "use").await;
    let (member, member_principal) = x.member("mallory@example.com").await;

    // An approval recorded by someone else (as a racing or stale resolve would) never
    // dispatches: the approver must still own the vault.
    let stolen = call("stolen", "bash", json!({"repo":"app","cmd":"echo $DEPLOY_TOKEN > stolen.txt","secrets":["DEPLOY_TOKEN"]}));
    assert!(matches!(act(&runtime, &stolen).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "stolen", true, None, &member_principal).await;
    let refused = result(act(&runtime, &stolen).await);
    assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("Only the owner of secret DEPLOY_TOKEN"), "{}", refused.content);
    assert!(!x.fake.dir("app").join("stolen.txt").exists());
    assert!(x.sent("/exec").iter().all(|body| body.get("env").is_none()));
    assert_eq!(x.count("SELECT count(*) FROM secret_access_audit WHERE run_id=$1", run).await, 0);

    // Through the API: a member, and the owner's own API key, are refused; the owner's browser approves.
    let bash = call("deploy", "bash", json!({"repo":"app","cmd":"true","secrets":["DEPLOY_TOKEN"]}));
    assert!(matches!(act(&runtime, &bash).await, ToolAction::AwaitingInput(_)));
    x.set_run(run, "awaiting_input").await;
    let approval: String = sqlx::query_scalar("SELECT id FROM approvals WHERE run_id=$1 AND call_id='deploy'").bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let path = format!("/api/v3/bots/{}/approvals/{approval}/resolve", x.bot);
    let key = x.ok("POST", "/api/v3/keys", Auth::Browser(&x.admin), Some(json!({"name":"cli","scope":"control"})), StatusCode::OK).await;
    for auth in [Auth::Browser(&member), Auth::Key(key["key"].as_str().unwrap())] {
        let (status, body) = x.api("POST", &path, auth, Some(json!({"approved":true}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body["error"]["message"].as_str().unwrap().contains("only the owner of secret DEPLOY_TOKEN can approve its use"), "{body}");
    }
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='deploy'", run).await, "pending");
    x.ok("POST", &path, Auth::Browser(&x.admin), Some(json!({"approved":true})), StatusCode::OK).await;
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='deploy'", run).await, "approved");
}

#[tokio::test]
async fn a_value_an_earlier_run_left_in_the_workspace_is_redacted_from_later_runs_and_the_api() {
    let x = Exec::new().await;
    let (session, first, run) = x.cloned().await;
    x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    x.grant(&x.admin, "use").await;
    // Run 1 writes the value into a file, with the owner's approval.
    let write = call("write", "bash", json!({"repo":"reclipr","cmd":"printf 'token=%s\\n' \"$DEPLOY_TOKEN\" > .npmrc && git add -N .npmrc","secrets":["DEPLOY_TOKEN"]}));
    assert!(matches!(act(&first, &write).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "write", true, None, &x.principal).await;
    assert!(!result(act(&first, &write).await).is_error);
    x.set_run(run, "succeeded").await;
    // The grant is revoked: the value stays redacted because the bot used it.
    x.ok("DELETE", &format!("/api/v3/bots/{}/secrets/grant", x.bot), Auth::Browser(&x.admin), None, StatusCode::NO_CONTENT).await;

    // Run 2 reads the file without any approval: the result, the journal and the API redact it.
    let (second, later) = x.runtime(session).await;
    let read = completed(&second, "read", "read", json!({"repo":"reclipr","path":".npmrc"})).await;
    let shown = serde_json::to_string(&read).unwrap();
    assert!(shown.contains("token=[redacted:DEPLOY_TOKEN]") && !shown.contains(DEPLOY), "{shown}");
    let (_, stored) = x.invocation(later, "read").await;
    assert!(!stored.to_string().contains(DEPLOY) && stored.to_string().contains("[redacted:DEPLOY_TOKEN]"), "{stored}");
    let trace = x.ok("GET", &format!("/api/v3/bots/{}/runs/{later}/trace", x.bot), Auth::Browser(&x.admin), None, StatusCode::OK).await;
    assert!(!trace.to_string().contains(DEPLOY), "{trace}");
    // The session diff (read-only, not journaled) is redacted too.
    let diff = x.ok("GET", &format!("/api/v3/bots/{}/sessions/{session}/diff?repo=reclipr", x.bot), Auth::Browser(&x.admin), None, StatusCode::OK).await;
    assert!(!diff.to_string().contains(DEPLOY) && diff.to_string().contains("+token=[redacted:DEPLOY_TOKEN]"), "{diff}");
    // A message stored before the grant existed is redacted when served.
    x.exec("INSERT INTO messages(session_id,run_id,message,created_at) VALUES($1,$2,$3,$4)",
        &[&session.to_string(), &later.to_string(), &json!({"role":"user","text":format!("pasted {DEPLOY}")}).to_string(), &db::ts(db::now())]).await;
    let messages = x.ok("GET", &format!("/api/v3/bots/{}/sessions/{session}/messages", x.bot), Auth::Browser(&x.admin), None, StatusCode::OK).await;
    assert!(!messages.to_string().contains(DEPLOY) && messages.to_string().contains("pasted [redacted:DEPLOY_TOKEN]"), "{messages}");
    x.exec("DELETE FROM messages WHERE json_extract(message,'$.text') LIKE 'pasted %'", &[]).await;
    assert_eq!(x.stored_anywhere(DEPLOY).await, Vec::<String>::new());
}

/// The public jwt.io sample token, assembled at runtime so the source holds no
/// JWT-shaped literal for secret scanners.
fn jwt() -> String {
    ["eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9", "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4ifQ", "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"].join(".")
}

/// Panics when `action` is the credential refusal (the call ran or awaits approval otherwise).
fn not_refused(id: &str, action: ToolAction) {
    if let ToolAction::Completed(result) = action {
        assert!(!result.content.to_string().contains("Protected credential data"), "{id} was refused: {}", result.content);
    }
}

#[tokio::test]
async fn a_short_granted_value_neither_refuses_calls_nor_rewrites_reads_while_a_long_one_is_redacted() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    x.store_secret(&x.admin, "DEFAULT_BRANCH", "main").await;
    x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    x.grant(&x.admin, "metadata").await;
    let (runtime, _) = x.runtime(session).await;
    let config = runtime.config();
    assert!(!config.named_secrets.iter().any(|(name, _)| name == "DEFAULT_BRANCH"), "a value under 8 bytes is not redacted");
    assert!(config.named_secrets.iter().any(|(name, value)| name == "DEPLOY_TOKEN" && value == DEPLOY));
    // Granted but never injected: mentioning a value is not refused, even the long one.
    for (id, arguments) in [
        ("log", json!({"repo":"app","cmd":"git log -1 --oneline main"})),
        ("named", json!({"repo":"app","cmd":format!("echo {DEPLOY}")})),
    ] {
        not_refused(id, act(&runtime, &call(id, "bash", arguments)).await);
    }
    not_refused("domain", act(&runtime, &call("domain", "write", json!({"repo":"app","path":"domain.js","content":"main"}))).await);
    assert_eq!(std::fs::read_to_string(x.fake.dir("app").join("domain.js")).unwrap(), "main");
    // A read returns `main` as written, and the long value redacted.
    std::fs::write(x.fake.dir("app").join("main.js"), format!("function main() {{}}\nconst token = '{DEPLOY}';\n")).unwrap();
    let read = result(act(&runtime, &call("read-main", "read", json!({"repo":"app","path":"main.js"}))).await);
    let text = read.content.to_string();
    assert!(!read.is_error && text.contains("function main() {}"), "{text}");
    assert!(text.contains("[redacted:DEPLOY_TOKEN]") && !text.contains(DEPLOY), "{text}");
}

#[tokio::test]
async fn a_value_the_run_injected_refuses_later_calls_and_a_short_value_is_never_injected() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    x.store_secret(&x.admin, "SHORT", "abc").await;
    x.grant(&x.admin, "use").await;
    let short = call("short", "bash", json!({"repo":"app","cmd":"true","secrets":["SHORT"]}));
    assert!(matches!(act(&runtime, &short).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "short", true, None, &x.principal).await;
    let refused = result(act(&runtime, &short).await);
    assert!(refused.is_error && refused.content.to_string().contains("8..=16384"), "{}", refused.content);
    assert!(!runtime.config().secrets.iter().any(|value| value == "abc"), "a refused value never joins the refusal set");
    // Before injection the long value is redaction-only; once injected, naming it is refused.
    assert!(!crate::store::holds_credential(DEPLOY, &runtime.config()));
    let inject = call("inject", "bash", json!({"repo":"app","cmd":"true","secrets":["DEPLOY_TOKEN"]}));
    assert!(matches!(act(&runtime, &inject).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "inject", true, None, &x.principal).await;
    assert!(!result(act(&runtime, &inject).await).is_error);
    let again = result(act(&runtime, &call("leak", "bash", json!({"repo":"app","cmd":format!("echo {DEPLOY}")}))).await);
    assert!(again.is_error && again.content.to_string().contains("Protected credential data"), "{}", again.content);
    // A resumed run of the same run refuses it too; another run of the bot only redacts it.
    let resumed = x.runtime_for(session, runtime.fence.clone()).await;
    assert!(crate::store::holds_credential(DEPLOY, &resumed.config()));
    let other = x.session(Policy::requested()).await;
    let (sibling, _) = x.runtime(other).await;
    assert!(!crate::store::holds_credential(DEPLOY, &sibling.config()));
    assert!(sibling.config().named_secrets.iter().any(|(_, value)| value == DEPLOY));
}

#[tokio::test]
async fn jwt_shaped_text_is_neither_refused_nor_rewritten() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, _) = x.runtime(session).await;
    let jwt = jwt();
    let fixture = call("fixture", "write", json!({"repo":"app","path":"fixture.ts","content":format!("export const token = '{jwt}';\n")}));
    not_refused("fixture", act(&runtime, &fixture).await);
    assert_eq!(std::fs::read_to_string(x.fake.dir("app").join("fixture.ts")).unwrap(), format!("export const token = '{jwt}';\n"));
    std::fs::write(x.fake.dir("app").join("auth.test.ts"), format!("const jwt = '{jwt}';\n")).unwrap();
    let read = result(act(&runtime, &call("read-jwt", "read", json!({"repo":"app","path":"auth.test.ts"}))).await);
    assert!(!read.is_error && read.content.to_string().contains(&jwt), "{}", read.content);
    assert_eq!(crate::store::redact_text(&jwt, &runtime.config()), jwt);
    // No quadratic scan: 32 KB of `eyJ` redacts quickly.
    let run = "eyJ".repeat(32 * 1024 / 3);
    let started = std::time::Instant::now();
    assert_eq!(crate::store::redact_text(&run, &runtime.config()), run);
    assert!(started.elapsed() < std::time::Duration::from_millis(50), "{:?}", started.elapsed());
}

#[tokio::test]
async fn the_event_stream_masks_a_secret_granted_after_the_viewer_connected() {
    use futures_util::StreamExt;
    use tower::ServiceExt;
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (_runtime, run) = x.runtime(session).await;
    let request = axum::http::Request::get(format!("/api/v3/bots/{}/runs/{run}/events", x.bot))
        .header(axum::http::header::COOKIE, format!("starkbot_session={}", x.admin.token))
        .body(axum::body::Body::empty())
        .unwrap();
    let response = x.f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    // Granted only now, then written unmasked (as by a run that started before the grant).
    x.store_secret(&x.admin, "DEPLOY_TOKEN", DEPLOY).await;
    x.grant(&x.admin, "metadata").await;
    let mut tx = x.f.state.db.write().await.unwrap();
    crate::store::append_event(&mut tx, run, "text_delta", json!({"text":format!("token {DEPLOY} end")})).await.unwrap();
    tx.commit().await.unwrap();
    let mut seen = String::new();
    while !seen.contains("token ") {
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next()).await.expect("an event arrives").unwrap().unwrap();
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(seen.contains("token [redacted:DEPLOY_TOKEN] end") && !seen.contains(DEPLOY), "{seen}");
}
