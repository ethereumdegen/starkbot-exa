//! In-memory token buckets for the unauthenticated sign-in and device endpoints. Process
//! memory only: a restart refills every bucket. Each bucket holds `capacity` tokens and
//! refills `capacity` per `period`; a request takes one token from every bucket it names,
//! or none when any is empty (then 429 with `Retry-After`). A refused request creates no
//! bucket, idle buckets are pruned at most once per [`PRUNE_EVERY`], and the map holds at
//! most [`MAX_BUCKETS`] (the least recently used are evicted beyond it).
use crate::{AppState, auth::ApiError};
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::request::Parts,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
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
/// Sign-in code or link sends to one canonical email (lowercased, `+tag` removed): one per
/// 30 s (so a resend replaces a still-valid code at most that often) and ten per hour.
pub const EMAIL_BURST: Rule = rule(1, Duration::from_secs(30));
pub const EMAIL_HOURLY: Rule = rule(10, HOUR);
/// Sign-in sends to one canonical email from one client IP: one sender alone cannot use up
/// the email's hourly quota.
pub const EMAIL_IP_HOURLY: Rule = rule(5, HOUR);
/// Sign-in sends from one client IP, and from everyone.
pub const SIGN_IN_IP: Rule = rule(20, HOUR);
pub const SIGN_IN_GLOBAL: Rule = rule(200, HOUR);
/// Device authorizations started from one client IP.
pub const DEVICE_IP: Rule = rule(10, HOUR);
/// Pending (unexpired, unapproved) device authorizations kept at once.
pub const MAX_PENDING_DEVICES: i64 = 500;

/// Most buckets kept at once; beyond it the least recently used tenth is evicted.
pub const MAX_BUCKETS: usize = 20_000;
/// How often buckets idle for an hour (full again under every rule here) are pruned.
pub const PRUNE_EVERY: Duration = Duration::from_secs(60);

struct Bucket {
    tokens: f64,
    updated: Instant,
}

struct Buckets {
    map: HashMap<String, Bucket>,
    pruned: Instant,
}

pub struct Limits {
    buckets: Mutex<Buckets>,
    max: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self::with_max(MAX_BUCKETS)
    }
}

impl Limits {
    fn with_max(max: usize) -> Self {
        Self { buckets: Mutex::new(Buckets { map: HashMap::new(), pruned: Instant::now() }), max: max.max(16) }
    }
    /// Takes one token from each `(key, rule)` bucket, or none: `Err(seconds)` until every
    /// one of them has a token again. Every bucket is checked before any is created or
    /// changed, so a refused request leaves the map as it was.
    pub fn take(&self, checks: &[(String, Rule)]) -> Result<(), u64> {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().expect("rate limit lock");
        if now.duration_since(buckets.pruned) >= PRUNE_EVERY {
            buckets.pruned = now;
            buckets.map.retain(|_, bucket| now.duration_since(bucket.updated) < HOUR);
        }
        let tokens = |map: &HashMap<String, Bucket>, key: &str, rule: &Rule| {
            let capacity = f64::from(rule.capacity);
            map.get(key).map_or(capacity, |bucket| {
                (bucket.tokens + now.duration_since(bucket.updated).as_secs_f64() * capacity / rule.period.as_secs_f64()).min(capacity)
            })
        };
        let mut wait = 0f64;
        for (key, rule) in checks {
            let available = tokens(&buckets.map, key, rule);
            if available < 1.0 {
                wait = wait.max((1.0 - available) * rule.period.as_secs_f64() / f64::from(rule.capacity));
            }
        }
        if wait > 0.0 {
            return Err(wait.ceil().max(1.0) as u64);
        }
        for (key, rule) in checks {
            let available = tokens(&buckets.map, key, rule);
            buckets.map.insert(key.clone(), Bucket { tokens: available - 1.0, updated: now });
        }
        if buckets.map.len() > self.max {
            // Evict the least recently used tenth (amortized: not on every insert).
            let excess = buckets.map.len() - self.max * 9 / 10;
            let mut times: Vec<Instant> = buckets.map.values().map(|bucket| bucket.updated).collect();
            let (_, cutoff, _) = times.select_nth_unstable(excess - 1);
            let cutoff = *cutoff;
            buckets.map.retain(|_, bucket| bucket.updated > cutoff || bucket.updated == now);
        }
        Ok(())
    }
    /// [`Self::take`] as a 429 `rate_limited` error.
    pub fn check(&self, checks: &[(String, Rule)]) -> Result<(), ApiError> {
        self.take(checks).map_err(ApiError::rate_limited)
    }
    /// Buckets held now.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.buckets.lock().expect("rate limit lock").map.len()
    }
    /// Refills every bucket (test fixtures that sign in repeatedly).
    #[cfg(test)]
    pub fn reset(&self) {
        self.buckets.lock().expect("rate limit lock").map.clear();
    }
    /// Refills the buckets whose key starts with `prefix` (tests that step past one rule).
    #[cfg(test)]
    pub fn forget(&self, prefix: &str) {
        self.buckets.lock().expect("rate limit lock").map.retain(|key, _| !key.starts_with(prefix));
    }
}

/// The client IP for rate limits, as a bucket key: with `CLIENT_IP_HEADER` that header's
/// value; else with `TRUST_PROXY_HEADERS=N` the Nth `X-Forwarded-For` entry from the right
/// (the address the outermost trusted proxy saw; entries further left are
/// client-supplied); else, or when that value is not an IP, the TCP peer. IPv6 addresses
/// are keyed by their /64 (one subscriber's usual allocation). `unknown` when no address
/// is available.
pub struct ClientIp(pub String);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Ok(ClientIp(client_ip(parts, state.config.client_ip_header.as_deref(), state.config.trusted_proxy_hops)))
    }
}

fn client_ip(parts: &Parts, header: Option<&str>, hops: usize) -> String {
    let forwarded = match header {
        Some(header) => parts.headers.get(header).and_then(|value| value.to_str().ok()).and_then(|value| value.trim().parse::<IpAddr>().ok()),
        None if hops > 0 => {
            let entries: Vec<&str> = parts
                .headers
                .get_all("x-forwarded-for")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .collect();
            entries.len().checked_sub(hops).and_then(|index| entries[index].parse::<IpAddr>().ok())
        }
        None => None,
    };
    forwarded
        .or_else(|| parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|ConnectInfo(addr)| addr.ip()))
        .map(ip_key)
        .unwrap_or_else(|| "unknown".into())
}

/// IPv4 (including IPv4-mapped IPv6) as the address; other IPv6 as its /64 prefix.
fn ip_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{}/64", Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(forwarded: &[&str], peer: Option<&str>) -> Parts {
        with_headers(&forwarded.iter().map(|value| ("x-forwarded-for", *value)).collect::<Vec<_>>(), peer)
    }

    fn with_headers(headers: &[(&str, &str)], peer: Option<&str>) -> Parts {
        let mut request = axum::http::Request::builder();
        for (name, value) in headers {
            request = request.header(*name, *value);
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
        assert_eq!(client_ip(&spoofed, None, 1), "203.0.113.9", "one proxy (Fly, Caddy): the rightmost entry");
        assert_eq!(client_ip(&spoofed, None, 2), "10.0.0.1");
        assert_eq!(client_ip(&spoofed, None, 0), "10.1.2.3", "untrusted headers are ignored");
        assert_eq!(client_ip(&parts(&["203.0.113.9"], Some("10.1.2.3:5000")), None, 2), "10.1.2.3", "too few entries: the peer");
        assert_eq!(client_ip(&parts(&["not-an-ip"], Some("10.1.2.3:5000")), None, 1), "10.1.2.3", "not an IP: the peer");
        assert_eq!(client_ip(&parts(&[], Some("10.1.2.3:5000")), None, 1), "10.1.2.3");
        assert_eq!(client_ip(&parts(&[], None), None, 0), "unknown");
    }

    /// Headers observed on a Render service: the client, then Cloudflare's edge, then
    /// Render's internal hop; Cloudflare also sets `cf-connecting-ip`.
    #[test]
    fn on_render_the_client_ip_comes_from_cf_connecting_ip() {
        let render = |forwarded: &str, cf: Option<&str>| {
            let mut headers = vec![("x-forwarded-for", forwarded)];
            headers.extend(cf.map(|cf| ("CF-Connecting-IP", cf)));
            with_headers(&headers, Some("10.30.207.194:41000"))
        };
        let sample = render("107.5.122.36, 172.70.100.99, 10.30.207.194", Some("107.5.122.36"));
        assert_eq!(client_ip(&sample, Some("cf-connecting-ip"), 0), "107.5.122.36");
        assert_eq!(client_ip(&sample, Some("cf-connecting-ip"), 2), "107.5.122.36", "the header takes precedence over the hop count");
        assert_eq!(client_ip(&sample, None, 2), "172.70.100.99", "two hops is the Cloudflare edge, the old misconfiguration");
        // A spoofed X-Forwarded-For prefix does not move the header's answer.
        let spoofed = render("6.6.6.6, 7.7.7.7,107.5.122.36, 172.70.100.99, 10.28.236.4", Some("107.5.122.36"));
        assert_eq!(client_ip(&spoofed, Some("cf-connecting-ip"), 0), "107.5.122.36");
        // Missing or unparsable: the peer.
        assert_eq!(client_ip(&render("107.5.122.36", None), Some("cf-connecting-ip"), 0), "10.30.207.194");
        assert_eq!(client_ip(&render("107.5.122.36", Some("107.5.122.36, 1.1.1.1")), Some("cf-connecting-ip"), 0), "10.30.207.194");
    }

    #[test]
    fn ipv6_clients_are_keyed_by_their_64() {
        let a = with_headers(&[("cf-connecting-ip", "2001:db8:1:2:aaaa::1")], None);
        let b = with_headers(&[("cf-connecting-ip", "2001:db8:1:2:ffff:1:2:3")], None);
        let other = with_headers(&[("cf-connecting-ip", "2001:db8:1:3::1")], None);
        let key = client_ip(&a, Some("cf-connecting-ip"), 0);
        assert_eq!(key, "2001:db8:1:2::/64");
        assert_eq!(client_ip(&b, Some("cf-connecting-ip"), 0), key);
        assert_ne!(client_ip(&other, Some("cf-connecting-ip"), 0), key);
        assert_eq!(client_ip(&parts(&[], Some("[::ffff:1.2.3.4]:80")), None, 0), "1.2.3.4", "IPv4-mapped stays IPv4");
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

    #[test]
    fn refused_requests_create_no_buckets() {
        let limits = Limits::default();
        let global = ("global".to_owned(), rule(1, HOUR));
        assert!(limits.take(&[global.clone(), ("email:first".into(), rule(5, HOUR))]).is_ok());
        assert_eq!(limits.len(), 2);
        for n in 0..5_000 {
            assert!(limits.take(&[global.clone(), (format!("email:{n}"), rule(5, HOUR)), (format!("ip:{n}"), rule(20, HOUR))]).is_err());
        }
        assert_eq!(limits.len(), 2, "the drained global bucket refused every request before any bucket was created");
    }

    #[test]
    fn the_bucket_map_is_bounded_and_stays_fast() {
        let limits = Limits::default();
        let started = Instant::now();
        for n in 0..100_000 {
            assert!(limits.take(&[(format!("email:{n}"), rule(1, HOUR))]).is_ok());
            assert!(limits.len() <= MAX_BUCKETS);
        }
        // Amortized eviction: 100k inserts past the cap, far from the old per-call scan.
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        // The most recent buckets survive eviction; the oldest are gone.
        assert!(limits.take(&[("email:99999".into(), rule(1, HOUR))]).is_err(), "the newest bucket is kept");
        assert!(limits.take(&[("email:0".into(), rule(1, HOUR))]).is_ok(), "the oldest bucket was evicted");
    }
}
