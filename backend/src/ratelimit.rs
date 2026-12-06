//! In-memory token buckets for the unauthenticated sign-in and device endpoints. Process
//! memory only: a restart refills every bucket. Each bucket holds `capacity` tokens and
//! refills `capacity` per `period`; a request takes one token from every bucket it names,
//! or none when any is empty (then 429 with `Retry-After`).
use crate::{AppState, auth::ApiError};
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::request::Parts,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

/// A bucket's size and the time it takes to refill completely.
#[derive(Clone, Copy)]
pub struct Rule {
    pub capacity: u32,
    pub period: Duration,
}
pub const MINUTE: Duration = Duration::from_secs(60);
pub const HOUR: Duration = Duration::from_secs(3600);
const fn rule(capacity: u32, period: Duration) -> Rule {
    Rule { capacity, period }
}
/// Sign-in code or link sends to one email: one per 30 s (so a resend replaces a still-valid
/// code at most that often) and five per hour.
pub const EMAIL_BURST: Rule = rule(1, Duration::from_secs(30));
pub const EMAIL_HOURLY: Rule = rule(5, HOUR);
/// Sign-in sends from one client IP, and from everyone.
pub const SIGN_IN_IP: Rule = rule(20, HOUR);
pub const SIGN_IN_GLOBAL: Rule = rule(200, HOUR);
/// Device authorizations started from one client IP.
pub const DEVICE_IP: Rule = rule(10, HOUR);
/// Pending (unexpired, unapproved) device authorizations kept at once.
pub const MAX_PENDING_DEVICES: i64 = 500;

/// Buckets beyond this many are pruned of full (idle) ones.
const PRUNE_AT: usize = 10_000;

struct Bucket {
    tokens: f64,
    updated: Instant,
}

#[derive(Default)]
pub struct Limits {
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl Limits {
    /// Takes one token from each `(key, rule)` bucket, or none: `Err(seconds)` until every
    /// one of them has a token again.
    pub fn take(&self, checks: &[(String, Rule)]) -> Result<(), u64> {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().expect("rate limit lock");
        if buckets.len() > PRUNE_AT {
            // A bucket idle for an hour is full again under every rule here.
            buckets.retain(|_, bucket| now.duration_since(bucket.updated) < HOUR);
        }
        let mut wait = 0f64;
        for (key, rule) in checks {
            let rate = f64::from(rule.capacity) / rule.period.as_secs_f64();
            let bucket = buckets.entry(key.clone()).or_insert(Bucket { tokens: f64::from(rule.capacity), updated: now });
            bucket.tokens = (bucket.tokens + now.duration_since(bucket.updated).as_secs_f64() * rate).min(f64::from(rule.capacity));
            bucket.updated = now;
            if bucket.tokens < 1.0 {
                wait = wait.max((1.0 - bucket.tokens) / rate);
            }
        }
        if wait > 0.0 {
            return Err(wait.ceil().max(1.0) as u64);
        }
        for (key, _) in checks {
            if let Some(bucket) = buckets.get_mut(key) {
                bucket.tokens -= 1.0;
            }
        }
        Ok(())
    }
    /// [`Self::take`] as a 429 `rate_limited` error.
    pub fn check(&self, checks: &[(String, Rule)]) -> Result<(), ApiError> {
        self.take(checks).map_err(ApiError::rate_limited)
    }
    /// Refills every bucket (test fixtures that sign in repeatedly).
    #[cfg(test)]
    pub fn reset(&self) {
        self.buckets.lock().expect("rate limit lock").clear();
    }
}

/// The client IP for rate limits: with `TRUST_PROXY_HEADERS=N` the Nth `X-Forwarded-For`
/// entry from the right (the address the outermost trusted proxy saw; entries further
/// left are client-supplied), otherwise the TCP peer. `unknown` when neither is available.
pub struct ClientIp(pub String);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Ok(ClientIp(client_ip(parts, state.config.trusted_proxy_hops)))
    }
}

fn client_ip(parts: &Parts, hops: usize) -> String {
    let forwarded = (hops > 0)
        .then(|| {
            let entries: Vec<&str> = parts
                .headers
                .get_all("x-forwarded-for")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .collect();
            entries.len().checked_sub(hops).map(|index| entries[index].chars().take(64).collect::<String>())
        })
        .flatten();
    forwarded
        .or_else(|| parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|ConnectInfo(addr)| addr.ip().to_string()))
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(forwarded: &[&str], peer: Option<&str>) -> Parts {
        let mut request = axum::http::Request::builder();
        for value in forwarded {
            request = request.header("x-forwarded-for", *value);
        }
        let (mut parts, ()) = request.body(()).unwrap().into_parts();
        if let Some(peer) = peer {
            parts.extensions.insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        }
        parts
    }

    #[test]
    fn the_client_ip_is_the_entry_the_outermost_trusted_proxy_appended() {
        let spoofed = parts(&["6.6.6.6, 10.0.0.1", "203.0.113.9"], Some("10.1.2.3:5000"));
        assert_eq!(client_ip(&spoofed, 1), "203.0.113.9", "one proxy (Fly, Caddy): the rightmost entry");
        assert_eq!(client_ip(&spoofed, 2), "10.0.0.1", "two proxies (Render: Cloudflare, then Render's proxy)");
        assert_eq!(client_ip(&spoofed, 0), "10.1.2.3", "untrusted headers are ignored");
        assert_eq!(client_ip(&parts(&["203.0.113.9"], Some("10.1.2.3:5000")), 2), "10.1.2.3", "too few entries: the peer");
        assert_eq!(client_ip(&parts(&[], Some("10.1.2.3:5000")), 1), "10.1.2.3");
        assert_eq!(client_ip(&parts(&[], None), 0), "unknown");
    }

    #[test]
    fn a_request_takes_a_token_from_every_bucket_or_from_none() {
        let limits = Limits::default();
        let pair = |a: &str| vec![(format!("a:{a}"), rule(1, Duration::from_secs(30))), ("b".to_owned(), rule(2, HOUR))];
        assert!(limits.take(&pair("x")).is_ok());
        let wait = limits.take(&pair("x")).unwrap_err();
        assert!((29..=30).contains(&wait), "{wait}");
        // The refused request took nothing from `b`: one more distinct key still fits.
        assert!(limits.take(&pair("y")).is_ok());
        assert!(limits.take(&pair("z")).unwrap_err() > 60, "`b` is now empty for most of an hour");
    }
}
