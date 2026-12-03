//! Per-client rate limiting and lockout after repeated failed logins.
//!
//! * Every client IP gets its own token bucket (implemented as GCRA, so a
//!   bucket is a single `Instant`): `RATE_LIMIT_BURST` requests at once, refilled
//!   at `RATE_LIMIT_PER_SECOND`.
//! * Responses with `401` to requests that carried an `Authorization` header
//!   (wrong `CardDAV` password or admin token) count as failed logins. After
//!   `AUTH_FAILURE_LIMIT` failures within `AUTH_FAILURE_WINDOW_SECS` the IP is
//!   locked out until the window ends. Unauthenticated 401 challenges, which
//!   every `CardDAV` client triggers first, are not counted.
//! * Rejected requests get `429 Too Many Requests` with `Retry-After`.
//! * The client IP is the TCP peer address. `X-Forwarded-For` is only used with
//!   `TRUST_FORWARDED_FOR=true` and only when the peer itself is a loopback or
//!   private address (i.e. a reverse proxy such as Caddy in the same Docker
//!   network). IPv6 clients are grouped by their /64 prefix.
//!
//! Memory is bounded: idle entries are dropped every [`CLEANUP_INTERVAL`] and at
//! most [`MAX_TRACKED_CLIENTS`] clients are tracked per table; beyond that, new
//! clients share one overflow entry.

// `Duration::from_mins` is newer than the MSRV (1.85).
#![allow(clippy::duration_suboptimal_units)]

use axum::{
    body::Body,
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use super::AppState;

const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
const MAX_TRACKED_CLIENTS: usize = 50_000;
/// Key for clients without a known address and for overflow entries.
const SHARED_KEY: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitSettings {
    /// Sustained requests per second and client IP.
    pub requests_per_second: u32,
    /// Requests a client may send at once before the sustained rate applies.
    pub burst: u32,
    /// Failed logins per IP within `auth_failure_window` before lockout.
    pub auth_failure_limit: u32,
    pub auth_failure_window: Duration,
    /// Use the last `X-Forwarded-For` entry when the peer is a private address.
    pub trust_forwarded_for: bool,
}

impl Default for RateLimitSettings {
    fn default() -> Self {
        Self {
            requests_per_second: 20,
            burst: 100,
            auth_failure_limit: 10,
            auth_failure_window: Duration::from_secs(15 * 60),
            trust_forwarded_for: false,
        }
    }
}

impl RateLimitSettings {
    /// Reads `RATE_LIMIT_PER_SECOND`, `RATE_LIMIT_BURST`, `AUTH_FAILURE_LIMIT`,
    /// `AUTH_FAILURE_WINDOW_SECS` and `TRUST_FORWARDED_FOR`; unset or empty
    /// variables keep their defaults.
    ///
    /// # Errors
    /// Returns an error if a variable is set to an invalid value.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let get = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
        let positive = |name: &str, default: u32| -> anyhow::Result<u32> {
            match get(name) {
                None => Ok(default),
                Some(v) => match v.trim().parse::<u32>() {
                    Ok(n) if n > 0 => Ok(n),
                    _ => anyhow::bail!("{name} must be a positive integer"),
                },
            }
        };
        let defaults = Self::default();
        let trust_forwarded_for = match get("TRUST_FORWARDED_FOR") {
            None => defaults.trust_forwarded_for,
            Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => anyhow::bail!("TRUST_FORWARDED_FOR must be true or false"),
            },
        };
        let window_default = u32::try_from(defaults.auth_failure_window.as_secs()).unwrap_or(900);
        Ok(Self {
            requests_per_second: positive("RATE_LIMIT_PER_SECOND", defaults.requests_per_second)?,
            burst: positive("RATE_LIMIT_BURST", defaults.burst)?,
            auth_failure_limit: positive("AUTH_FAILURE_LIMIT", defaults.auth_failure_limit)?,
            auth_failure_window: Duration::from_secs(u64::from(positive(
                "AUTH_FAILURE_WINDOW_SECS",
                window_default,
            )?)),
            trust_forwarded_for,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct AuthFailures {
    count: u32,
    window_start: Instant,
}

#[derive(Debug, Default)]
struct Tables {
    /// GCRA "theoretical arrival time" per client.
    buckets: HashMap<IpAddr, Instant>,
    failures: HashMap<IpAddr, AuthFailures>,
    last_cleanup: Option<Instant>,
}

#[derive(Debug)]
pub struct RateLimiter {
    settings: RateLimitSettings,
    emission_interval: Duration,
    tables: Mutex<Tables>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    /// Limiter with the default settings (no `X-Forwarded-For` trust).
    #[must_use]
    pub fn new() -> Self {
        Self::with_settings(RateLimitSettings::default())
    }

    #[must_use]
    pub fn with_settings(settings: RateLimitSettings) -> Self {
        let emission_interval = Duration::from_secs(1) / settings.requests_per_second.max(1);
        Self {
            settings,
            emission_interval,
            tables: Mutex::new(Tables::default()),
        }
    }

    /// # Errors
    /// See [`RateLimitSettings::from_env`].
    pub fn from_env() -> anyhow::Result<Self> {
        let settings = RateLimitSettings::from_env()?;
        if settings.trust_forwarded_for {
            tracing::info!("rate limiting uses X-Forwarded-For from private-network proxies");
        }
        Ok(Self::with_settings(settings))
    }

    fn tables(&self) -> MutexGuard<'_, Tables> {
        // The tables hold no invariants that a panic could break.
        self.tables.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Determines the client address used as rate-limit key.
    fn client_ip(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> IpAddr {
        let Some(peer) = peer.map(|p| p.to_canonical()) else {
            return SHARED_KEY;
        };
        let forwarded = if self.settings.trust_forwarded_for && is_private_peer(peer) {
            last_forwarded_for(headers)
        } else {
            None
        };
        limit_key(forwarded.unwrap_or(peer))
    }

    /// Checks the lockout and the token bucket. `Err` holds the time to wait.
    fn check(&self, client: IpAddr, now: Instant) -> Result<(), Duration> {
        let mut tables = self.tables();
        self.maybe_cleanup(&mut tables, now);

        if let Some(f) = tables.failures.get(&client) {
            let ends = f.window_start + self.settings.auth_failure_window;
            if f.count >= self.settings.auth_failure_limit && now < ends {
                return Err(ends - now);
            }
        }

        let key = slot(&tables.buckets, client);
        let tat = tables.buckets.get(&key).copied().unwrap_or(now).max(now);
        let new_tat = tat + self.emission_interval;
        let limit = now + self.emission_interval * self.settings.burst;
        if new_tat > limit {
            return Err(new_tat - limit);
        }
        tables.buckets.insert(key, new_tat);
        Ok(())
    }

    /// Records a failed login. Returns `true` when this failure triggers a lockout.
    fn record_auth_failure(&self, client: IpAddr, now: Instant) -> bool {
        let window = self.settings.auth_failure_window;
        let limit = self.settings.auth_failure_limit;
        let mut tables = self.tables();
        let key = slot(&tables.failures, client);
        let entry = tables.failures.entry(key).or_insert(AuthFailures {
            count: 0,
            window_start: now,
        });
        if now.duration_since(entry.window_start) >= window {
            *entry = AuthFailures {
                count: 0,
                window_start: now,
            };
        }
        entry.count = entry.count.saturating_add(1);
        entry.count == limit
    }

    fn maybe_cleanup(&self, tables: &mut Tables, now: Instant) {
        let full = tables.buckets.len() >= MAX_TRACKED_CLIENTS
            || tables.failures.len() >= MAX_TRACKED_CLIENTS;
        let due = tables
            .last_cleanup
            .is_none_or(|last| now.duration_since(last) >= CLEANUP_INTERVAL);
        if !(due || full) {
            return;
        }
        let window = self.settings.auth_failure_window;
        // A bucket whose arrival time has passed is full again: same as unknown.
        tables.buckets.retain(|_, tat| *tat > now);
        tables
            .failures
            .retain(|_, f| now.duration_since(f.window_start) < window);
        tables.last_cleanup = Some(now);
    }

    #[cfg(test)]
    fn tracked(&self) -> (usize, usize) {
        let t = self.tables();
        (t.buckets.len(), t.failures.len())
    }
}

/// Uses the client's own entry if there is room, otherwise the shared overflow entry.
fn slot<V>(map: &HashMap<IpAddr, V>, client: IpAddr) -> IpAddr {
    if map.len() < MAX_TRACKED_CLIENTS || map.contains_key(&client) {
        client
    } else {
        SHARED_KEY
    }
}

/// IPv4 addresses are used as-is; IPv6 addresses are reduced to their /64 prefix,
/// because a single host usually controls a whole /64.
fn limit_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// Loopback, RFC 1918, link-local and IPv6 unique-local peers may be proxies.
fn is_private_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// The last `X-Forwarded-For` entry is the one added by the proxy directly in
/// front of galcard; earlier entries are client-controlled.
fn last_forwarded_for(headers: &HeaderMap) -> Option<IpAddr> {
    let last = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .rfind(|v| !v.is_empty())?;
    last.parse::<IpAddr>()
        .ok()
        .or_else(|| last.parse::<SocketAddr>().ok().map(|s| s.ip()))
        .map(|ip| ip.to_canonical())
}

fn too_many_requests(retry_after: Duration) -> Response {
    let secs = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
    let mut response = (StatusCode::TOO_MANY_REQUESTS, "too many requests\n").into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(secs.max(1)));
    response
}

pub(super) async fn middleware(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }
    let limiter = &state.rate_limiter;
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let client = limiter.client_ip(peer, request.headers());
    if let Err(retry_after) = limiter.check(client, Instant::now()) {
        return too_many_requests(retry_after);
    }
    let sent_credentials = request.headers().contains_key(header::AUTHORIZATION);
    let response = next.run(request).await;
    if sent_credentials
        && response.status() == StatusCode::UNAUTHORIZED
        && limiter.record_auth_failure(client, Instant::now())
    {
        // No IP address in the log (privacy); the count is enough to notice attacks.
        tracing::warn!(
            limit = limiter.settings.auth_failure_limit,
            "client locked out after repeated failed logins"
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    fn limiter(rps: u32, burst: u32, failures: u32, trust: bool) -> RateLimiter {
        RateLimiter::with_settings(RateLimitSettings {
            requests_per_second: rps,
            burst,
            auth_failure_limit: failures,
            auth_failure_window: Duration::from_secs(60),
            trust_forwarded_for: trust,
        })
    }

    fn xff(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_str(value).unwrap_or_else(|e| panic!("{e}")),
        );
        h
    }

    #[test]
    fn burst_then_rejected_with_retry_after() {
        let l = limiter(10, 5, 10, false);
        let now = Instant::now();
        let a = ip("203.0.113.1");
        for _ in 0..5 {
            assert_eq!(l.check(a, now), Ok(()));
        }
        let wait = l.check(a, now).err().unwrap_or_default();
        assert!(
            wait > Duration::ZERO && wait <= Duration::from_millis(100),
            "{wait:?}"
        );
        // After one emission interval one more request fits.
        assert_eq!(l.check(a, now + Duration::from_millis(100)), Ok(()));
        assert!(l.check(a, now + Duration::from_millis(100)).is_err());
    }

    #[test]
    fn clients_are_limited_independently() {
        let l = limiter(1, 2, 10, false);
        let now = Instant::now();
        let (a, b) = (ip("203.0.113.1"), ip("203.0.113.2"));
        assert!(l.check(a, now).is_ok() && l.check(a, now).is_ok());
        assert!(l.check(a, now).is_err());
        assert!(l.check(b, now).is_ok());
    }

    #[test]
    fn failed_logins_lock_out_until_window_ends() {
        let l = limiter(1000, 1000, 3, false);
        let now = Instant::now();
        let a = ip("203.0.113.7");
        assert!(!l.record_auth_failure(a, now));
        assert!(!l.record_auth_failure(a, now));
        assert!(l.check(a, now).is_ok());
        assert!(l.record_auth_failure(a, now + Duration::from_secs(10)));
        let wait = l.check(a, now + Duration::from_secs(10)).err();
        assert_eq!(wait, Some(Duration::from_secs(50)));
        assert!(
            l.check(ip("203.0.113.8"), now).is_ok(),
            "other IPs unaffected"
        );
        assert!(l.check(a, now + Duration::from_secs(60)).is_ok());
    }

    #[test]
    fn failure_window_restarts() {
        let l = limiter(1000, 1000, 2, false);
        let now = Instant::now();
        let a = ip("203.0.113.9");
        l.record_auth_failure(a, now);
        // The first failure has expired, so this starts a new window.
        assert!(!l.record_auth_failure(a, now + Duration::from_secs(61)));
        assert!(l.check(a, now + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn cleanup_drops_idle_entries() {
        let l = limiter(10, 5, 3, false);
        let now = Instant::now();
        l.check(ip("203.0.113.1"), now).ok();
        l.record_auth_failure(ip("203.0.113.2"), now);
        assert_eq!(l.tracked(), (1, 1));
        l.check(ip("203.0.113.3"), now + Duration::from_secs(120))
            .ok();
        assert_eq!(l.tracked(), (1, 0), "only the new client remains");
    }

    #[test]
    fn forwarded_for_ignored_unless_trusted() {
        let l = limiter(1, 1, 1, false);
        let h = xff("198.51.100.4");
        assert_eq!(l.client_ip(Some(ip("10.0.0.2")), &h), ip("10.0.0.2"));
        assert_eq!(l.client_ip(None, &h), SHARED_KEY);
    }

    #[test]
    fn forwarded_for_used_from_private_proxy_only() {
        let l = limiter(1, 1, 1, true);
        let h = xff("1.2.3.4, 198.51.100.4");
        assert_eq!(l.client_ip(Some(ip("172.18.0.3")), &h), ip("198.51.100.4"));
        assert_eq!(l.client_ip(Some(ip("127.0.0.1")), &h), ip("198.51.100.4"));
        assert_eq!(
            l.client_ip(Some(ip("::ffff:10.0.0.1")), &h),
            ip("198.51.100.4")
        );
        // A public peer could forge the header.
        assert_eq!(l.client_ip(Some(ip("203.0.113.5")), &h), ip("203.0.113.5"));
        // Garbage or missing header: fall back to the peer.
        assert_eq!(
            l.client_ip(Some(ip("172.18.0.3")), &xff("unknown")),
            ip("172.18.0.3")
        );
        assert_eq!(
            l.client_ip(Some(ip("172.18.0.3")), &HeaderMap::new()),
            ip("172.18.0.3")
        );
    }

    #[test]
    fn ipv6_grouped_by_prefix() {
        let l = limiter(1, 1, 1, false);
        let h = HeaderMap::new();
        assert_eq!(
            l.client_ip(Some(ip("2001:db8:1:2:aaaa::1")), &h),
            ip("2001:db8:1:2::")
        );
        assert_eq!(
            l.client_ip(Some(ip("::ffff:203.0.113.1")), &h),
            ip("203.0.113.1")
        );
    }

    #[test]
    fn retry_after_header_is_rounded_up() {
        let r = too_many_requests(Duration::from_millis(1500));
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            r.headers().get(header::RETRY_AFTER),
            Some(&HeaderValue::from(2u64))
        );
        let r = too_many_requests(Duration::from_millis(10));
        assert_eq!(
            r.headers().get(header::RETRY_AFTER),
            Some(&HeaderValue::from(1u64))
        );
    }

    #[test]
    fn settings_from_env() {
        let s = RateLimitSettings::from_lookup(|_| None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(s, RateLimitSettings::default());

        let s = RateLimitSettings::from_lookup(|n| match n {
            "TRUST_FORWARDED_FOR" => Some("TRUE".into()),
            "RATE_LIMIT_PER_SECOND" => Some("5".into()),
            "AUTH_FAILURE_WINDOW_SECS" => Some("30".into()),
            "RATE_LIMIT_BURST" => Some(" ".into()),
            _ => None,
        })
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(s.trust_forwarded_for);
        assert_eq!(s.requests_per_second, 5);
        assert_eq!(s.burst, 100);
        assert_eq!(s.auth_failure_window, Duration::from_secs(30));

        for (name, value) in [
            ("TRUST_FORWARDED_FOR", "maybe"),
            ("RATE_LIMIT_BURST", "0"),
            ("AUTH_FAILURE_LIMIT", "-1"),
        ] {
            let r = RateLimitSettings::from_lookup(|n| (n == name).then(|| value.to_string()));
            assert!(r.is_err(), "{name}={value}");
        }
    }
}
