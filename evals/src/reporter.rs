//! Live upload of a suite run to the target bot's evals API, so the bot's Evals
//! page shows each attempt and Jev verdict as it lands. Uploads run beside the
//! eval: a failed upload is a warning and never fails, delays or alters it.
//! While the run is live the uploader re-sends progress at least every
//! [`HEARTBEAT`]; the server marks a run that stops reporting `abandoned`.
use crate::{http::HttpApi, ledger::Ledger};
use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::{future::Future, sync::Arc, time::Duration};
use uuid::Uuid;

/// Longest quiet period between uploads of a live run. Cases wait minutes on the
/// agent without recording anything; the server abandons runs silent for 10.
pub const HEARTBEAT: Duration = Duration::from_secs(60);

pub struct Reporter {
    api: HttpApi,
    bot: Uuid,
    id: Uuid,
    heartbeat: Duration,
}

fn warn(message: &str) {
    eprintln!("warning: eval upload: {message} (the eval continues; results stay local)");
}

impl Reporter {
    /// Create the `running` record; `None` (after a warning) when the target refuses.
    pub async fn start(api: HttpApi, bot: Uuid, suite: &str, results: &Value) -> Option<Self> {
        let created = api
            .request::<Value>(
                "POST",
                &format!("/bots/{bot}/evals"),
                Some(json!({"suite": suite, "status": "running", "results": results})),
            )
            .await
            .and_then(|created| {
                created["id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .context("evals response lacks id")
            });
        match created {
            Ok(id) => Some(Self {
                api,
                bot,
                id,
                heartbeat: HEARTBEAT,
            }),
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
                &format!("/bots/{}/evals/{}", self.bot, self.id),
                Some(json!({"status": status, "results": results})),
            )
            .await
        {
            warn(&format!("could not update eval run {}: {error:#}", self.id));
        }
    }

    /// Run `work` (the eval; `Ok((results, failed))`), uploading `progress()`
    /// after every ledger change and at least every heartbeat, then upload its
    /// outcome: `passed`/`failed` with the final results, or `error` with the
    /// last progress. When `interrupted` resolves first (with the signal's name),
    /// `work` is dropped and the outcome is a "harness interrupted" error, uploaded
    /// the same way. Otherwise returns `work`'s outcome unchanged.
    pub async fn track<W, P, I>(
        reporter: Option<Arc<Self>>,
        ledger: Arc<Ledger>,
        progress: P,
        work: W,
        interrupted: I,
    ) -> Result<(Value, bool)>
    where
        W: Future<Output = Result<(Value, bool)>>,
        P: Fn() -> Value + Send + Sync + 'static,
        I: Future<Output = &'static str>,
    {
        let work = async {
            tokio::select! {
                outcome = work => outcome,
                signal = interrupted => Err(anyhow!("harness interrupted by {signal}")),
            }
        };
        let Some(reporter) = reporter else {
            return work.await;
        };
        let progress = Arc::new(progress);
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        // A separate task: the eval's own futures keep running while an upload waits.
        let uploader = tokio::spawn({
            let (reporter, progress) = (reporter.clone(), progress.clone());
            async move {
                let start = tokio::time::Instant::now() + reporter.heartbeat;
                let mut heartbeat = tokio::time::interval_at(start, reporter.heartbeat);
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut stopped => break,
                        () = ledger.changed() => {}
                        _ = heartbeat.tick() => {}
                    }
                    reporter.put("running", &progress()).await;
                    heartbeat.reset();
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

/// SIGINT and SIGTERM (Ctrl-C elsewhere). Once installed they no longer terminate
/// the process for its remaining lifetime, so the installer must exit itself.
pub struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    pub fn install() -> Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())
                    .context("install SIGINT handler")?,
                terminate: signal(SignalKind::terminate())
                    .context("install SIGTERM handler")?,
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    async fn recv(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => "SIGINT",
                _ = self.terminate.recv() => "SIGTERM",
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "Ctrl-C"
        }
    }

    /// Resolves with the first signal's name (for [`Reporter::track`]); from then
    /// on another signal exits the process at once, without waiting for uploads.
    pub async fn first(mut self) -> &'static str {
        let signal = self.recv().await;
        eprintln!(
            "{signal}: stopping the eval and uploading partial results as `error`; send it again to exit immediately"
        );
        tokio::spawn(async move {
            let again = self.recv().await;
            eprintln!("{again}: exiting without waiting for the upload");
            std::process::exit(130);
        });
        signal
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
    use std::{
        future::pending,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Instant,
    };

    const BOT: Uuid = Uuid::from_u128(1);
    const RUN: Uuid = Uuid::from_u128(7);

    /// Every PUT the target received, with when it arrived (the run's `updated_at`).
    type Uploads = Arc<Mutex<Vec<(Instant, Value)>>>;

    /// A target whose evals API accepts the POST, then answers every PUT with `status`.
    async fn target(uploads: Uploads, status: StatusCode) -> HttpApi {
        let app = Router::new()
            .route("/api/v3/me", get(|| async { Json(json!({"user":{"role":"member"},"credential":{"kind":"api_key","scope":"control"}})) }))
            .route(&format!("/api/v3/bots/{BOT}/evals"), post(|| async { (StatusCode::CREATED, Json(json!({"id":RUN}))) }))
            .route(&format!("/api/v3/bots/{BOT}/evals/{RUN}"), put(move |State(uploads): State<Uploads>, Json(body): Json<Value>| async move {
                uploads.lock().unwrap().push((Instant::now(), body));
                (status, Json(json!({"id":RUN})))
            }))
            .with_state(uploads);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        HttpApi::new(format!("http://{address}"), "sbe_test".into())
            .await
            .unwrap()
    }

    async fn reporter(uploads: Uploads, status: StatusCode) -> Arc<Reporter> {
        let api = target(uploads, status).await;
        let reporter = Reporter::start(api, BOT, "s", &json!({"cases":[],"totals":{}})).await.unwrap();
        assert_eq!(reporter.id(), RUN);
        Arc::new(reporter)
    }

    fn sent(uploads: &Uploads) -> Vec<Value> {
        uploads.lock().unwrap().iter().map(|(_, body)| body.clone()).collect()
    }

    fn progress(ledger: &Arc<Ledger>) -> impl Fn() -> Value + Send + Sync + 'static {
        let ledger = ledger.clone();
        move || json!({"cases":[{"id":"a","attempts":ledger.snapshot("a")}],"totals":{}})
    }

    #[tokio::test]
    async fn failing_uploads_never_change_the_eval_outcome_or_drain_the_ledger() {
        let uploads = Uploads::default();
        let reporter = Some(reporter(uploads.clone(), StatusCode::SERVICE_UNAVAILABLE).await);
        let ledger = Arc::new(Ledger::default());
        let work = {
            let ledger = ledger.clone();
            async move {
                ledger.record("a", empty_attempt(1));
                tokio::time::sleep(Duration::from_millis(100)).await;
                ledger.record("a", empty_attempt(2));
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok((json!({"cases":[],"totals":{"passed":1}}), false))
            }
        };
        let outcome = Reporter::track(reporter.clone(), ledger.clone(), progress(&ledger), work, pending()).await.unwrap();
        assert_eq!(outcome, (json!({"cases":[],"totals":{"passed":1}}), false));
        assert_eq!(ledger.snapshot("a").len(), 2, "partial uploads leave every attempt");
        let sent = sent(&uploads);
        let statuses: Vec<&str> = sent.iter().map(|u| u["status"].as_str().unwrap()).collect();
        assert_eq!(statuses.last(), Some(&"passed"), "{statuses:?}");
        assert!(statuses.len() >= 2 && statuses[..statuses.len() - 1].iter().all(|s| *s == "running"), "{statuses:?}");
        assert_eq!(sent[statuses.len() - 2]["results"]["cases"][0]["attempts"].as_array().unwrap().len(), 2);

        // A harness failure is reported as `error` and still returned unchanged.
        let failed = Reporter::track(reporter, ledger.clone(), progress(&ledger), async { bail!("disk full") }, pending()).await;
        assert_eq!(format!("{:#}", failed.unwrap_err()), "disk full");
        let (_, last) = uploads.lock().unwrap().last().cloned().unwrap();
        assert_eq!((last["status"].as_str(), last["results"]["error"].as_str()), (Some("error"), Some("disk full")));
        assert_eq!(last["results"]["cases"][0]["attempts"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn heartbeats_keep_a_quiet_run_fresh_on_the_server() {
        let uploads = Uploads::default();
        let mut reporter = reporter(uploads.clone(), StatusCode::OK).await;
        Arc::get_mut(&mut reporter).unwrap().heartbeat = Duration::from_millis(40);
        let ledger = Arc::new(Ledger::default());
        ledger.record("a", empty_attempt(1));
        // A case waiting on the agent: nothing lands in the ledger for a long while.
        let quiet = Duration::from_millis(600);
        let started = Instant::now();
        let work = async move {
            tokio::time::sleep(quiet).await;
            Ok((json!({"cases":[],"totals":{}}), false))
        };
        Reporter::track(Some(reporter), ledger.clone(), progress(&ledger), work, pending()).await.unwrap();
        let uploads = uploads.lock().unwrap().clone();
        let beats: Vec<_> = uploads.iter().filter(|(_, body)| body["status"] == "running").collect();
        assert!(beats.len() >= 4, "{} heartbeats in {quiet:?}", beats.len());
        assert!(beats.iter().all(|(_, body)| body["results"]["cases"][0]["attempts"].as_array().unwrap().len() == 1), "heartbeats carry the current progress");
        // The server's updated_at (time of the latest PUT) never lags by much.
        let mut times: Vec<Instant> = vec![started];
        times.extend(uploads.iter().map(|(at, _)| *at));
        let stalest = times.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap();
        assert!(stalest < Duration::from_millis(250), "updated_at went {stalest:?} without a refresh");
        assert_eq!(uploads.last().unwrap().1["status"], "passed");
    }

    #[tokio::test]
    async fn an_interrupt_uploads_partial_results_as_an_error_and_drops_the_eval() {
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let uploads = Uploads::default();
        let reporter = Some(reporter(uploads.clone(), StatusCode::OK).await);
        let ledger = Arc::new(Ledger::default());
        let dropped = Arc::new(AtomicBool::new(false));
        let work = {
            let (ledger, guard) = (ledger.clone(), Guard(dropped.clone()));
            async move {
                let _guard = guard;
                ledger.record("a", empty_attempt(1));
                pending::<()>().await;
                Ok((json!({}), false))
            }
        };
        let interrupted = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            "SIGTERM"
        };
        let track = Reporter::track(reporter, ledger.clone(), progress(&ledger), work, interrupted);
        let outcome = tokio::time::timeout(Duration::from_secs(10), track).await.expect("an interrupt ends a never-ending eval");
        assert_eq!(format!("{:#}", outcome.unwrap_err()), "harness interrupted by SIGTERM");
        assert!(dropped.load(Ordering::SeqCst), "the eval (and its agent runs) is dropped");
        let sent = sent(&uploads);
        let last = sent.last().unwrap();
        assert_eq!((last["status"].as_str(), last["results"]["error"].as_str()), (Some("error"), Some("harness interrupted by SIGTERM")));
        assert_eq!(last["results"]["cases"][0]["attempts"].as_array().unwrap().len(), 1, "partial results are kept");
        assert!(sent[..sent.len() - 1].iter().all(|u| u["status"] == "running"));

        // Without uploads an interrupt still ends the eval with the same error.
        let outcome = Reporter::track(None, ledger.clone(), progress(&ledger), pending(), async { "SIGINT" }).await;
        assert_eq!(format!("{:#}", outcome.unwrap_err()), "harness interrupted by SIGINT");
    }

    #[tokio::test]
    async fn an_unreachable_target_disables_uploads() {
        let mut api = target(Uploads::default(), StatusCode::OK).await;
        api.base = "http://127.0.0.1:9".into();
        assert!(Reporter::start(api, BOT, "s", &json!({"cases":[],"totals":{}})).await.is_none());
        let ledger = Arc::new(Ledger::default());
        let outcome = Reporter::track(None, ledger.clone(), progress(&ledger), async { Ok((json!({}), true)) }, pending()).await.unwrap();
        assert_eq!(outcome, (json!({}), true));
    }
}
