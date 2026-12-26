use std::future::{Ready, ready};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, HttpBody as _};
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::future::Either;
use governor::clock::{Clock, DefaultClock};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use http_body_util::Limited;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tower::{Layer, Service};
use uuid::Uuid;

use crate::auth::unavailable;
use crate::{LEAGUE_IMPORT, LEAGUE_SCHEMA, Problem};

/// Every request this API takes is a small form or JSON document, but for a league file.
const MAX_BODY_BYTES: usize = 64 * 1024;
/// A league of 50 teams after five seasons is 11 MB.
pub(crate) const MAX_LEAGUE_FILE_BYTES: usize = 16 * 1024 * 1024;

fn max_body_bytes(method: &Method, path: &str) -> usize {
    if method == Method::POST && path == LEAGUE_IMPORT {
        MAX_LEAGUE_FILE_BYTES
    } else {
        MAX_BODY_BYTES
    }
}

/// Who is asking: an IPv4 address, or an IPv6 /64, which one subscriber can rotate through freely.
type IpKey = IpAddr;

/// Requests that share a budget per caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Each one sends an email.
    SignInEmail,
    /// Opening and confirming sign-in links, and passkey sign-ins.
    SignIn,
    /// Authorization requests and consent.
    Authorize,
    /// Token, revocation and introspection endpoints.
    Token,
    /// Client registration.
    Register,
    /// Everything else not exempt.
    Api,
}

const CLASSES: [Class; 6] = [
    Class::SignInEmail,
    Class::SignIn,
    Class::Authorize,
    Class::Token,
    Class::Register,
    Class::Api,
];

impl Class {
    /// `None` exempts the request: probes, the spec and discovery metadata, which caches absorb.
    fn of(method: &Method, path: &str) -> Option<Self> {
        if matches!(
            path,
            "/healthz" | "/readyz" | "/openapi.json" | LEAGUE_SCHEMA
        ) || path.starts_with("/.well-known/")
        {
            return None;
        }
        Some(match (method.as_str(), path) {
            ("POST", "/auth/email") => Self::SignInEmail,
            (_, "/auth/email/verify" | "/auth/passkey" | "/auth/passkey/options") => Self::SignIn,
            (_, "/oauth/authorize" | "/oauth/consent") => Self::Authorize,
            (_, "/oauth/token" | "/oauth/revoke" | "/oauth/introspect") => Self::Token,
            ("POST", "/oauth/register") => Self::Register,
            _ => Self::Api,
        })
    }

    /// A burst, then one more request every `period`.
    fn quota(self) -> Quota {
        let (burst, period) = match self {
            Self::SignInEmail => (5, Duration::from_mins(6)),
            Self::SignIn => (20, Duration::from_secs(3)),
            Self::Authorize => (30, Duration::from_secs(1)),
            Self::Token => (200, Duration::from_millis(50)),
            Self::Register => (5, Duration::from_mins(10)),
            Self::Api => (300, Duration::from_millis(20)),
        };
        quota(burst, period)
    }

    fn index(self) -> usize {
        CLASSES.iter().position(|class| *class == self).unwrap_or(0)
    }
}

fn quota(burst: u32, period: Duration) -> Quota {
    Quota::with_period(period)
        .unwrap_or_else(|| Quota::per_second(NonZeroU32::MIN))
        .allow_burst(NonZeroU32::new(burst).unwrap_or(NonZeroU32::MIN))
}

/// What one client application may do across all its users: generous, since public clients'
/// ids are no secret, but enough to stop one app from crowding out the rest.
const CLIENT_BURST: u32 = 1000;
const CLIENT_PERIOD: Duration = Duration::from_millis(10);

/// Checks of rules and formulas, and matchdays scored on request, for one account. Checks take
/// turns: a burst of the slowest takes 2.5 s, half of what a request may wait. Scoring holds a
/// database connection, and a burst holds half of an instance's.
const EVALUATION_BURST: u32 = 10;
const EVALUATION_PERIOD: Duration = Duration::from_secs(3);

/// League files one account may import.
const IMPORT_BURST: u32 = 3;
const IMPORT_PERIOD: Duration = Duration::from_mins(10);

/// League files held in memory at a time, whoever sends them.
const IMPORTS_AT_ONCE: usize = 4;
/// What an import may take, so by then a place is free.
const IMPORT_WAIT: Duration = Duration::from_secs(10);

/// Per-instance request budgets. Each instance counts on its own, so behind a load balancer a
/// caller can get up to as many budgets as there are instances; the limits are sized for that.
#[derive(Debug, Clone)]
pub struct Limits(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    by_ip: Vec<DefaultKeyedRateLimiter<IpKey>>,
    by_client: DefaultKeyedRateLimiter<Uuid>,
    evaluations_by_account: DefaultKeyedRateLimiter<Uuid>,
    /// Held by the check that is running.
    checking: Arc<Mutex<()>>,
    imports_by_account: DefaultKeyedRateLimiter<Uuid>,
    importing: Arc<Semaphore>,
    /// Held while a league file is parsed and checked.
    reading: Arc<Mutex<()>>,
    trusted_proxy_hops: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self::new(0)
    }
}

/// When to come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryAfter(pub Duration);

impl RetryAfter {
    pub fn header(self) -> HeaderValue {
        let secs = self.0.as_secs() + u64::from(self.0.subsec_nanos() > 0);
        HeaderValue::from(secs.max(1))
    }
}

impl IntoResponse for RetryAfter {
    fn into_response(self) -> Response {
        let mut response = Problem::new(StatusCode::TOO_MANY_REQUESTS)
            .with_detail("too many requests; retry after the time in Retry-After")
            .into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, self.header());
        response
    }
}

impl Limits {
    /// `trusted_proxy_hops` is how many proxies in front of this server append to
    /// `X-Forwarded-For`; with none, the peer address is the caller.
    #[must_use]
    pub fn new(trusted_proxy_hops: usize) -> Self {
        Self(Arc::new(Inner {
            by_ip: CLASSES
                .iter()
                .map(|class| RateLimiter::keyed(class.quota()))
                .collect(),
            by_client: RateLimiter::keyed(quota(CLIENT_BURST, CLIENT_PERIOD)),
            evaluations_by_account: RateLimiter::keyed(quota(EVALUATION_BURST, EVALUATION_PERIOD)),
            checking: Arc::default(),
            imports_by_account: RateLimiter::keyed(quota(IMPORT_BURST, IMPORT_PERIOD)),
            importing: Arc::new(Semaphore::new(IMPORTS_AT_ONCE)),
            reading: Arc::default(),
            trusted_proxy_hops,
        }))
    }

    fn check_ip(&self, class: Class, ip: IpAddr) -> Result<(), RetryAfter> {
        self.0.by_ip[class.index()]
            .check_key(&key(ip))
            .map_err(|not_until| {
                RetryAfter(not_until.wait_time_from(DefaultClock::default().now()))
            })
    }

    pub fn check_client(&self, client_id: Uuid) -> Result<(), RetryAfter> {
        self.0.by_client.check_key(&client_id).map_err(|not_until| {
            RetryAfter(not_until.wait_time_from(DefaultClock::default().now()))
        })
    }

    /// Spends one unit of what the account may ask for that evaluates rules.
    pub fn check_account(&self, account_id: Uuid) -> Result<(), RetryAfter> {
        self.0
            .evaluations_by_account
            .check_key(&account_id)
            .map_err(|not_until| {
                RetryAfter(not_until.wait_time_from(DefaultClock::default().now()))
            })
    }

    /// Runs `check`, on rules or a formula the account sent, away from the threads that answer
    /// requests. One runs at a time: the slowest keep a processor busy for a quarter of a second.
    /// Answers 429 to an account over its budget, before it waits for a turn.
    pub async fn check_in_turn<T: Send + 'static>(
        &self,
        account_id: Uuid,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Response> {
        self.check_account(account_id)
            .map_err(IntoResponse::into_response)?;
        self.in_turn(check).await
    }

    /// As `check_in_turn`, for a request that has paid from another budget.
    pub async fn in_turn<T: Send + 'static>(
        &self,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Response> {
        let turn = Arc::clone(&self.0.checking).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            // A request that times out does not stop its check, which keeps the turn until it ends.
            let _turn = turn;
            check()
        })
        .await
        .map_err(|error| unavailable(&error).into_response())
    }

    /// Takes a place among the files in memory, which the account has until it drops the permit, and
    /// spends one of its imports. A server without a free place spends none.
    pub fn admit_import(&self, account_id: Uuid) -> Result<OwnedSemaphorePermit, RetryAfter> {
        let place = Arc::clone(&self.0.importing)
            .try_acquire_owned()
            .map_err(|_| RetryAfter(IMPORT_WAIT))?;
        self.0
            .imports_by_account
            .check_key(&account_id)
            .map_err(|not_until| {
                RetryAfter(not_until.wait_time_from(DefaultClock::default().now()))
            })?;
        Ok(place)
    }

    /// Waits until no other league file is being parsed and checked, which takes several times
    /// the memory of its bytes.
    pub async fn turn_to_read(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.0.reading).lock_owned().await
    }

    /// Forgets callers whose budgets have refilled, bounding memory to recent traffic.
    pub fn prune(&self) {
        for limiter in &self.0.by_ip {
            limiter.retain_recent();
            limiter.shrink_to_fit();
        }
        self.0.by_client.retain_recent();
        self.0.by_client.shrink_to_fit();
        self.0.evaluations_by_account.retain_recent();
        self.0.evaluations_by_account.shrink_to_fit();
        self.0.imports_by_account.retain_recent();
        self.0.imports_by_account.shrink_to_fit();
    }

    /// The caller's address: the peer, or with trusted proxies the entry the outermost one
    /// appended to `X-Forwarded-For`. Entries further left are the caller's to forge.
    fn caller(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<IpAddr> {
        let hops = self.0.trusted_proxy_hops;
        if hops == 0 {
            return peer;
        }
        let forwarded: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .collect();
        forwarded
            .len()
            .checked_sub(hops)
            .and_then(|index| forwarded[index].parse().ok())
            .or(peer)
    }
}

fn key(ip: IpAddr) -> IpKey {
    let IpAddr::V6(v6) = ip else {
        return ip;
    };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return IpAddr::V4(v4);
    }
    IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !((1u128 << 64) - 1)))
}

impl Limits {
    /// Spends one unit of the caller's budget for the request's class; `Err` when it is spent.
    /// Requests whose caller cannot be told (no peer address, as in unit tests) pass.
    fn admit(&self, request: &Request) -> Result<(), RetryAfter> {
        let Some(class) = Class::of(request.method(), request.uri().path()) else {
            return Ok(());
        };
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip());
        let Some(ip) = self.caller(peer, request.headers()) else {
            return Ok(());
        };
        self.check_ip(class, ip).inspect_err(|_| {
            tracing::debug!(?class, %ip, "rate limited");
        })
    }
}

/// Answers 429 to callers over their budget and 413 to bodies over `max_body_bytes`. A
/// plain service rather than `middleware::from_fn` and `RequestBodyLimitLayer`, which box futures,
/// clone the inner service and wrap both bodies on every request, bodiless probes included.
impl<S> Layer<S> for Limits {
    type Service = Limit<S>;

    fn layer(&self, inner: S) -> Limit<S> {
        Limit {
            limits: self.clone(),
            inner,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Limit<S> {
    limits: Limits,
    inner: S,
}

impl<S> Service<Request> for Limit<S>
where
    S: Service<Request, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Either<Ready<Result<Response, S::Error>>, S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        if let Err(retry) = self.limits.admit(&request) {
            return Either::Left(ready(Ok(retry.into_response())));
        }
        let max = max_body_bytes(request.method(), request.uri().path());
        let declared = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<usize>().ok());
        if declared.is_some_and(|length| length > max) {
            let too_large = Problem::new(StatusCode::PAYLOAD_TOO_LARGE).into_response();
            return Either::Left(ready(Ok(too_large)));
        }
        // Undeclared lengths are cut off while reading; the extractors answer 413 for them.
        let request = if request.body().size_hint().exact() == Some(0) {
            request
        } else {
            request.map(|body| Body::new(Limited::new(body, max)))
        };
        Either::Right(self.inner.call(request))
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use tokio::sync::oneshot;

    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("ip")
    }

    #[test]
    fn classifies_requests() {
        assert_eq!(Class::of(&Method::GET, "/healthz"), None);
        assert_eq!(Class::of(&Method::GET, "/.well-known/jwks.json"), None);
        assert_eq!(Class::of(&Method::GET, LEAGUE_SCHEMA), None);
        assert_eq!(
            Class::of(&Method::POST, "/auth/email"),
            Some(Class::SignInEmail)
        );
        assert_eq!(
            Class::of(&Method::GET, "/auth/email/verify"),
            Some(Class::SignIn)
        );
        assert_eq!(
            Class::of(&Method::POST, "/auth/passkey/options"),
            Some(Class::SignIn)
        );
        assert_eq!(
            Class::of(&Method::POST, "/oauth/consent"),
            Some(Class::Authorize)
        );
        assert_eq!(
            Class::of(&Method::POST, "/oauth/introspect"),
            Some(Class::Token)
        );
        assert_eq!(
            Class::of(&Method::POST, "/oauth/register"),
            Some(Class::Register)
        );
        assert_eq!(
            Class::of(&Method::GET, "/oauth/register/x"),
            Some(Class::Api)
        );
        assert_eq!(Class::of(&Method::GET, "/account"), Some(Class::Api));
    }

    #[test]
    fn keys_ipv6_by_slash_64() {
        assert_eq!(
            key(ip("2001:db8:1:2:aaaa::1")),
            key(ip("2001:db8:1:2:bbbb::2"))
        );
        assert_ne!(key(ip("2001:db8:1:2::1")), key(ip("2001:db8:1:3::1")));
        assert_eq!(key(ip("::ffff:203.0.113.7")), ip("203.0.113.7"));
        assert_eq!(key(ip("203.0.113.7")), ip("203.0.113.7"));
    }

    #[test]
    fn trusts_only_the_configured_proxies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "6.6.6.6, 198.51.100.1".parse().expect("header"),
        );
        headers.append("x-forwarded-for", "203.0.113.9".parse().expect("header"));
        let peer = Some(ip("10.0.0.1"));
        assert_eq!(Limits::new(0).caller(peer, &headers), peer);
        assert_eq!(
            Limits::new(1).caller(peer, &headers),
            Some(ip("203.0.113.9"))
        );
        assert_eq!(
            Limits::new(2).caller(peer, &headers),
            Some(ip("198.51.100.1"))
        );
        assert_eq!(
            Limits::new(5).caller(peer, &headers),
            peer,
            "too few hops recorded"
        );
        assert_eq!(Limits::new(1).caller(peer, &HeaderMap::new()), peer);
        headers.insert("x-forwarded-for", "not an ip".parse().expect("header"));
        assert_eq!(Limits::new(1).caller(peer, &headers), peer);
    }

    #[test]
    fn spends_a_burst_then_refuses() {
        let limits = Limits::default();
        let caller = ip("203.0.113.7");
        for _ in 0..5 {
            assert_eq!(limits.check_ip(Class::SignInEmail, caller), Ok(()));
        }
        let retry = limits
            .check_ip(Class::SignInEmail, caller)
            .expect_err("limited");
        assert!(retry.0 > Duration::from_mins(5), "{retry:?}");
        assert_eq!(retry.header(), HeaderValue::from(360u64));
        assert_eq!(
            limits.check_ip(Class::SignIn, caller),
            Ok(()),
            "classes are separate"
        );
        assert_eq!(
            limits.check_ip(Class::SignInEmail, ip("203.0.113.8")),
            Ok(()),
            "callers are separate"
        );
        limits.prune();
        assert!(
            limits.check_ip(Class::SignInEmail, caller).is_err(),
            "pruning keeps live buckets"
        );
    }

    #[test]
    fn limits_each_client() {
        let limits = Limits::default();
        let client = Uuid::nil();
        for _ in 0..CLIENT_BURST {
            assert_eq!(limits.check_client(client), Ok(()));
        }
        assert!(limits.check_client(client).is_err());
        assert_eq!(limits.check_client(Uuid::max()), Ok(()));
    }

    #[tokio::test]
    async fn checks_run_one_at_a_time_off_the_thread_and_to_their_end() {
        let limits = Limits::default();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let (start, started) = oneshot::channel();
        let mut abandoned = Box::pin(limits.check_in_turn(Uuid::nil(), move || {
            start.send(()).expect("the test waits for the start");
            ended.recv_timeout(Duration::from_secs(10))
        }));
        // This test has one thread, which a check on it would hold to its end.
        tokio::select! {
            biased;
            _ = &mut abandoned => panic!("ended early"),
            started = started => started.expect("started"),
        }
        drop(abandoned);

        let mut next = pin!(limits.check_in_turn(Uuid::nil(), || 7));
        let early = tokio::time::timeout(Duration::from_millis(50), &mut next).await;
        assert!(early.is_err(), "the check nobody waits for still runs");
        drop(end);
        assert_eq!(next.await.expect("checked"), 7);
    }

    #[tokio::test]
    async fn an_account_over_its_budget_of_checks_is_refused_without_waiting_for_a_turn() {
        let limits = Limits::default();
        for _ in 0..EVALUATION_BURST {
            assert!(limits.check_in_turn(Uuid::nil(), || ()).await.is_ok());
        }
        assert!(
            limits.check_in_turn(Uuid::max(), || ()).await.is_ok(),
            "accounts are separate"
        );

        let _turn = limits.0.checking.lock().await;
        let refused = limits
            .check_in_turn(Uuid::nil(), || ())
            .await
            .expect_err("limited");
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "3");
    }

    #[test]
    fn retry_after_rounds_up_to_whole_seconds() {
        assert_eq!(
            RetryAfter(Duration::from_millis(1)).header(),
            HeaderValue::from(1u64)
        );
        assert_eq!(
            RetryAfter(Duration::from_millis(1500)).header(),
            HeaderValue::from(2u64)
        );
        assert_eq!(RetryAfter(Duration::ZERO).header(), HeaderValue::from(1u64));
    }
}
