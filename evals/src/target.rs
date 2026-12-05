//! Which instance and bot `suite` runs against. Each of the two is taken from
//! the first of: `--url`/`--bot`, `STARKBOT_URL`/`STARKBOT_BOT_ID`, the suite's
//! optional `target`. The bot may be a UUID or an exact bot name.
use crate::{
    http::{HttpApi, check_origin},
    suite_config::Target,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

pub const URL_ENV: &str = "STARKBOT_URL";
pub const BOT_ENV: &str = "STARKBOT_BOT_ID";

/// `--url`/`--bot` from the command line.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub url: Option<String>,
    pub bot: Option<String>,
}

/// A target value and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sourced {
    pub value: String,
    pub source: &'static str,
}

/// Instance and bot reference chosen before any network call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub url: Sourced,
    pub bot: Sourced,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Bot {
    pub id: Uuid,
    pub name: String,
}

/// The target after the bot reference was looked up on the instance.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub url: Sourced,
    pub bot: Bot,
    pub bot_source: &'static str,
}

fn first(candidates: [(&'static str, Option<String>); 3]) -> Option<Sourced> {
    candidates.into_iter().find_map(|(source, value)| {
        let value = value?.trim().to_owned();
        (!value.is_empty()).then_some(Sourced { value, source })
    })
}

/// Pick the URL and bot by precedence; `env` reads environment variables.
pub fn select(
    overrides: &Overrides,
    suite: &Target,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Selected> {
    let url = first([
        ("--url", overrides.url.clone()),
        (URL_ENV, env(URL_ENV)),
        ("the suite's target.url", suite.url.clone()),
    ])
    .with_context(|| {
        format!("no target instance: pass --url, set {URL_ENV}, or set target.url in the suite")
    })?;
    check_origin(&url.value).with_context(|| format!("target URL from {}", url.source))?;
    let bot = first([
        ("--bot", overrides.bot.clone()),
        (BOT_ENV, env(BOT_ENV)),
        ("the suite's target.bot", suite.bot.clone()),
    ])
    .with_context(|| {
        format!(
            "no target bot: pass --bot, set {BOT_ENV}, or set target.bot in the suite (a bot UUID or name)"
        )
    })?;
    Ok(Selected { url, bot })
}

/// Find the bot a UUID or exact name refers to. Unknown and ambiguous names are errors.
pub async fn find_bot(api: &HttpApi, wanted: &str) -> Result<Bot> {
    if let Ok(id) = Uuid::parse_str(wanted) {
        return api
            .request("GET", &format!("/bots/{id}"), None)
            .await
            .with_context(|| format!("bot {id} is not on {}", api.base));
    }
    #[derive(Deserialize)]
    struct Bots {
        bots: Vec<Bot>,
    }
    let Bots { bots } = api
        .request("GET", "/bots", None)
        .await
        .with_context(|| format!("list the bots on {} to find {wanted:?}", api.base))?;
    let named: Vec<&Bot> = bots.iter().filter(|bot| bot.name == wanted).collect();
    match named.as_slice() {
        [bot] => Ok((*bot).clone()),
        [] => {
            let names: Vec<String> = bots.iter().map(|bot| format!("{:?}", bot.name)).collect();
            bail!(
                "no bot named {wanted:?} on {} (names are exact); its bots: {}",
                api.base,
                if names.is_empty() {
                    "none".into()
                } else {
                    names.join(", ")
                }
            )
        }
        several => {
            let ids: Vec<String> = several.iter().map(|bot| bot.id.to_string()).collect();
            bail!(
                "{} bots on {} are named {wanted:?} ({}); pass the bot's UUID instead",
                several.len(),
                api.base,
                ids.join(", ")
            )
        }
    }
}

impl Selected {
    pub async fn resolve(self, api: &HttpApi) -> Result<Resolved> {
        let bot = find_bot(api, &self.bot.value)
            .await
            .with_context(|| format!("target bot from {}", self.bot.source))?;
        Ok(Resolved {
            url: self.url,
            bot,
            bot_source: self.bot.source,
        })
    }
}

impl Resolved {
    /// The origin as the API client uses it, without a trailing slash.
    pub fn origin(&self) -> &str {
        self.url.value.trim_end_matches('/')
    }
    /// One line for the terminal.
    pub fn describe(&self) -> String {
        format!(
            "{} (from {}), bot {:?} {} (from {})",
            self.origin(),
            self.url.source,
            self.bot.name,
            self.bot.id,
            self.bot_source
        )
    }
    /// `target` in config.json, results.json and the uploaded results.
    pub fn json(&self) -> Value {
        json!({
            "url": self.origin(),
            "url_from": self.url.source,
            "bot_id": self.bot.id,
            "bot_name": self.bot.name,
            "bot_from": self.bot_source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Path, http::StatusCode, routing::get};
    use std::collections::HashMap;

    fn suite(url: Option<&str>, bot: Option<&str>) -> Target {
        Target {
            url: url.map(Into::into),
            bot: bot.map(Into::into),
            ..Target::default()
        }
    }
    fn overrides(url: Option<&str>, bot: Option<&str>) -> Overrides {
        Overrides {
            url: url.map(Into::into),
            bot: bot.map(Into::into),
        }
    }
    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| vars.get(name).cloned()
    }
    fn picked(selected: &Selected) -> (&str, &str, &str, &str) {
        (
            selected.url.value.as_str(),
            selected.url.source,
            selected.bot.value.as_str(),
            selected.bot.source,
        )
    }

    #[test]
    fn flags_beat_environment_beat_suite_for_each_field() {
        let file = suite(Some("https://file.test"), Some("FileBot"));
        let vars = env(&[(URL_ENV, "https://env.test"), (BOT_ENV, "EnvBot")]);

        let all = select(
            &overrides(Some("http://127.0.0.1:9"), Some("FlagBot")),
            &file,
            &vars,
        )
        .unwrap();
        assert_eq!(
            picked(&all),
            ("http://127.0.0.1:9", "--url", "FlagBot", "--bot")
        );

        let env_only = select(&Overrides::default(), &file, &vars).unwrap();
        assert_eq!(
            picked(&env_only),
            ("https://env.test", URL_ENV, "EnvBot", BOT_ENV)
        );

        let file_only = select(&Overrides::default(), &file, env(&[])).unwrap();
        assert_eq!(
            picked(&file_only),
            (
                "https://file.test",
                "the suite's target.url",
                "FileBot",
                "the suite's target.bot"
            )
        );

        // Fields resolve independently, and blank values fall through.
        let mixed = select(
            &overrides(None, Some("FlagBot")),
            &file,
            env(&[(URL_ENV, "https://env.test"), (BOT_ENV, "  ")]),
        )
        .unwrap();
        assert_eq!(
            picked(&mixed),
            ("https://env.test", URL_ENV, "FlagBot", "--bot")
        );
        let mixed = select(&Overrides::default(), &file, env(&[(BOT_ENV, "EnvBot")])).unwrap();
        assert_eq!(
            picked(&mixed),
            (
                "https://file.test",
                "the suite's target.url",
                "EnvBot",
                BOT_ENV
            )
        );
    }

    #[test]
    fn a_missing_or_unsafe_target_is_a_clear_error() {
        let none = Target::default();
        let error = format!(
            "{:#}",
            select(&Overrides::default(), &none, env(&[])).unwrap_err()
        );
        assert!(
            error.contains("--url") && error.contains(URL_ENV) && error.contains("target.url"),
            "{error}"
        );

        let url_only = select(
            &Overrides::default(),
            &none,
            env(&[(URL_ENV, "https://env.test")]),
        );
        let error = format!("{:#}", url_only.unwrap_err());
        assert!(
            error.contains("--bot") && error.contains(BOT_ENV) && error.contains("target.bot"),
            "{error}"
        );

        let insecure = select(
            &overrides(Some("http://example.test"), Some("b")),
            &none,
            env(&[]),
        );
        let error = format!("{:#}", insecure.unwrap_err());
        assert!(
            error.contains("from --url") && error.contains("HTTPS"),
            "{error}"
        );
        let path = select(
            &Overrides::default(),
            &none,
            env(&[(URL_ENV, "https://x.test/api"), (BOT_ENV, "b")]),
        );
        assert!(format!("{:#}", path.unwrap_err()).contains(URL_ENV));
    }

    const PRIMARY: Uuid = Uuid::from_u128(1);
    const TWIN_A: Uuid = Uuid::from_u128(2);
    const TWIN_B: Uuid = Uuid::from_u128(3);

    /// An instance with bots "Primary" and two named "Twin".
    async fn instance() -> HttpApi {
        let bots = json!([
            {"id": PRIMARY, "name": "Primary", "color": "#112233"},
            {"id": TWIN_A, "name": "Twin", "color": "#112233"},
            {"id": TWIN_B, "name": "Twin", "color": "#112233"},
        ]);
        let one = bots.clone();
        let app = Router::new()
            .route("/api/v3/me", get(|| async { Json(json!({"user":{"role":"member"},"credential":{"kind":"api_key","scope":"control"}})) }))
            .route("/api/v3/bots", get(move || async move { Json(json!({"bots": bots, "has_more": false})) }))
            .route("/api/v3/bots/{id}", get(move |Path(id): Path<Uuid>| async move {
                match one.as_array().unwrap().iter().find(|bot| bot["id"] == json!(id)) {
                    Some(bot) => Ok(Json(bot.clone())),
                    None => Err(StatusCode::NOT_FOUND),
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        HttpApi::new(format!("http://{address}"), "sbe_test".into())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn bots_resolve_by_uuid_or_exact_name() {
        let api = instance().await;
        let primary = Bot {
            id: PRIMARY,
            name: "Primary".into(),
        };
        assert_eq!(find_bot(&api, "Primary").await.unwrap(), primary);
        assert_eq!(find_bot(&api, &PRIMARY.to_string()).await.unwrap(), primary);
        assert_eq!(
            find_bot(&api, &TWIN_B.to_string()).await.unwrap().name,
            "Twin",
            "a UUID picks one of same-named bots"
        );

        let ambiguous = format!("{:#}", find_bot(&api, "Twin").await.unwrap_err());
        assert!(
            ambiguous.contains("2 bots")
                && ambiguous.contains(&TWIN_A.to_string())
                && ambiguous.contains(&TWIN_B.to_string())
                && ambiguous.contains("UUID"),
            "{ambiguous}"
        );
        let unknown = format!("{:#}", find_bot(&api, "primary").await.unwrap_err());
        assert!(
            unknown.contains("no bot named \"primary\"")
                && unknown.contains("\"Primary\", \"Twin\", \"Twin\""),
            "{unknown}"
        );
        let missing = format!(
            "{:#}",
            find_bot(&api, &Uuid::from_u128(9).to_string())
                .await
                .unwrap_err()
        );
        assert!(
            missing.contains("is not on") && missing.contains("404"),
            "{missing}"
        );
    }

    #[tokio::test]
    async fn the_resolved_target_records_values_and_sources() {
        let api = instance().await;
        let selected = select(
            &overrides(None, Some("Primary")),
            &suite(Some(&api.base), None),
            env(&[]),
        )
        .unwrap();
        let resolved = selected.resolve(&api).await.unwrap();
        assert_eq!(
            resolved.json(),
            json!({"url": api.base, "url_from": "the suite's target.url", "bot_id": PRIMARY, "bot_name": "Primary", "bot_from": "--bot"})
        );
        assert!(resolved.describe().contains("bot \"Primary\""));

        let wrong = select(
            &overrides(None, Some("Nope")),
            &suite(Some(&api.base), None),
            env(&[]),
        )
        .unwrap();
        let error = format!("{:#}", wrong.resolve(&api).await.unwrap_err());
        assert!(error.starts_with("target bot from --bot"), "{error}");
    }
}
