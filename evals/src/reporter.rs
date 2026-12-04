//! Live upload of a suite run to the target's eval-runs API, so the bot's Evals
//! page shows each attempt and Jev verdict as it lands. Uploads run beside the
//! eval: a failed upload is a warning and never fails, delays or alters it.
use crate::{http::HttpApi, ledger::Ledger};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{future::Future, sync::Arc};
use uuid::Uuid;

pub struct Reporter {
    api: HttpApi,
    id: Uuid,
}

fn warn(message: &str) {
    eprintln!("warning: eval upload: {message} (the eval continues; results stay local)");
}

impl Reporter {
    /// Create the `running` record; `None` (after a warning) when the target refuses.
    pub async fn start(api: HttpApi, suite: &str, results: &Value) -> Option<Self> {
        let created = api
            .request::<Value>(
                "POST",
                "/eval-runs",
                Some(json!({"suite": suite, "status": "running", "results": results})),
            )
            .await
            .and_then(|created| {
                created["id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .context("eval-runs response lacks id")
            });
        match created {
            Ok(id) => Some(Self { api, id }),
            Err(error) => {
                warn(&format!("could not create the eval run: {error:#}"));
                None
            }
        }
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    async fn put(&self, status: &str, results: &Value) {
        if let Err(error) = self
            .api
            .request::<Value>(
                "PUT",
                &format!("/eval-runs/{}", self.id),
                Some(json!({"status": status, "results": results})),
            )
            .await
        {
            warn(&format!("could not update eval run {}: {error:#}", self.id));
        }
    }

    /// Run `work` (the eval; `Ok((results, failed))`), uploading `progress()`
    /// after every ledger change, then upload its outcome: `passed`/`failed`
    /// with the final results, or `error` with the last progress. Returns
    /// `work`'s outcome unchanged.
    pub async fn track<W, P>(
        reporter: Option<Arc<Self>>,
        ledger: Arc<Ledger>,
        progress: P,
        work: W,
    ) -> Result<(Value, bool)>
    where
        W: Future<Output = Result<(Value, bool)>>,
        P: Fn() -> Value + Send + Sync + 'static,
    {
        let Some(reporter) = reporter else {
            return work.await;
        };
        let progress = Arc::new(progress);
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        // A separate task: the eval's own futures keep running while an upload waits.
        let uploader = tokio::spawn({
            let (reporter, progress) = (reporter.clone(), progress.clone());
            async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut stopped => break,
                        () = ledger.changed() => reporter.put("running", &progress()).await,
                    }
                }
            }
        });
        let outcome = work.await;
        let _ = stop.send(());
        let _ = uploader.await;
        match &outcome {
            Ok((results, failed)) => {
                reporter
                    .put(if *failed { "failed" } else { "passed" }, results)
                    .await
            }
            Err(error) => {
                let mut results = progress();
                results["error"] = json!(format!("{error:#}"));
                reporter.put("error", &results).await
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot_agent::empty_attempt;
    use anyhow::bail;
    use axum::{
        Json, Router,
        extract::State,
        http::StatusCode,
        routing::{get, post, put},
    };
    use std::sync::Mutex;

    const PROJECT: Uuid = Uuid::from_u128(1);
    const RUN: Uuid = Uuid::from_u128(7);

    /// A target whose eval-runs API accepts the POST, then fails every PUT.
    async fn target(uploads: Arc<Mutex<Vec<Value>>>) -> HttpApi {
        let app = Router::new()
            .route("/api/v2/me", get(|| async { Json(json!({"projects":[{"id":PROJECT,"role":"member"}]})) }))
            .route(&format!("/api/v2/projects/{PROJECT}/eval-runs"), post(|| async { (StatusCode::CREATED, Json(json!({"id":RUN}))) }))
            .route(&format!("/api/v2/projects/{PROJECT}/eval-runs/{RUN}"), put(|State(uploads): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                uploads.lock().unwrap().push(body);
                StatusCode::SERVICE_UNAVAILABLE
            }))
            .with_state(uploads);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        HttpApi::new(format!("http://{address}"), "sbe_test".into(), PROJECT)
            .await
            .unwrap()
    }

    fn progress(ledger: &Arc<Ledger>) -> impl Fn() -> Value + Send + Sync + 'static {
        let ledger = ledger.clone();
        move || json!({"cases":[{"id":"a","attempts":ledger.snapshot("a")}],"totals":{}})
    }

    #[tokio::test]
    async fn failing_uploads_never_change_the_eval_outcome_or_drain_the_ledger() {
        let uploads = Arc::new(Mutex::new(vec![]));
        let api = target(uploads.clone()).await;
        let reporter = Reporter::start(api, "s", &json!({"cases":[],"totals":{}}))
            .await
            .map(Arc::new);
        assert_eq!(reporter.as_ref().map(|r| r.id()), Some(RUN));
        let ledger = Arc::new(Ledger::default());
        let work = {
            let ledger = ledger.clone();
            async move {
                ledger.record("a", empty_attempt(1));
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                ledger.record("a", empty_attempt(2));
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                Ok((json!({"cases":[],"totals":{"passed":1}}), false))
            }
        };
        let outcome = Reporter::track(reporter.clone(), ledger.clone(), progress(&ledger), work).await.unwrap();
        assert_eq!(outcome, (json!({"cases":[],"totals":{"passed":1}}), false));
        assert_eq!(ledger.snapshot("a").len(), 2, "partial uploads leave every attempt");
        let sent = uploads.lock().unwrap().clone();
        let statuses: Vec<&str> = sent.iter().map(|u| u["status"].as_str().unwrap()).collect();
        assert_eq!(statuses.last(), Some(&"passed"), "{statuses:?}");
        assert!(statuses.len() >= 2 && statuses[..statuses.len() - 1].iter().all(|s| *s == "running"), "{statuses:?}");
        assert_eq!(sent[statuses.len() - 2]["results"]["cases"][0]["attempts"].as_array().unwrap().len(), 2);

        // A harness failure is reported as `error` and still returned unchanged.
        let failed = Reporter::track(reporter, ledger.clone(), progress(&ledger), async { bail!("disk full") }).await;
        assert_eq!(format!("{:#}", failed.unwrap_err()), "disk full");
        let last = uploads.lock().unwrap().last().cloned().unwrap();
        assert_eq!((last["status"].as_str(), last["results"]["error"].as_str()), (Some("error"), Some("disk full")));
        assert_eq!(last["results"]["cases"][0]["attempts"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_unreachable_target_disables_uploads() {
        let api = target(Arc::default()).await;
        let mut api = api;
        api.base = "http://127.0.0.1:9".into();
        assert!(Reporter::start(api, "s", &json!({"cases":[],"totals":{}})).await.is_none());
        let ledger = Arc::new(Ledger::default());
        let outcome = Reporter::track(None, ledger.clone(), progress(&ledger), async { Ok((json!({}), true)) }).await.unwrap();
        assert_eq!(outcome, (json!({}), true));
    }
}
