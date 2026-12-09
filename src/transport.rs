use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use http::header::{DATE, RETRY_AFTER};
use http::{HeaderMap, Method, StatusCode};
use reqwest::{Client, IntoUrl, Request, RequestBuilder};

use crate::error::{ClientError, ClientResult};

const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const BACKOFF_BASE: Duration = Duration::from_secs(1);
const RATE_LIMIT_RESET: &str = "x-ratelimit-reset";
const LONGEST_HINT_SECONDS: u64 = 366 * 86_400;

/// The product a request goes to; it only shapes error text.
#[derive(Clone, Copy, Debug)]
pub struct Upstream {
    name: &'static str,
    action: &'static str,
}

pub const JIRA: Upstream = Upstream {
    name: "Jira",
    action: "Jira request",
};
pub const JIRA_UPLOAD: Upstream = Upstream {
    name: "Jira",
    action: "Jira attachment upload",
};
pub const CONFLUENCE: Upstream = Upstream {
    name: "Confluence",
    action: "Confluence request",
};
pub const BITBUCKET: Upstream = Upstream {
    name: "Bitbucket",
    action: "Bitbucket request",
};

/// Bounds on resending one upstream request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Sends per request, the first one included; 1 turns retries off.
    pub max_attempts: u32,
    /// Longest single wait; a server that asks for more fails the call at once.
    pub max_wait: Duration,
    /// Time one request may spend sending and waiting; no retry starts past it.
    pub budget: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            max_wait: Duration::from_secs(20),
            budget: Duration::from_secs(40),
        }
    }
}

impl RetryPolicy {
    /// Wait before the next send, or `None` to stop. `attempt` counts the sends so far, `spent` the time
    /// used so far, `unit` is uniform in [0, 1). A server-named wait is never shortened.
    fn next_wait(
        &self,
        attempt: u32,
        spent: Duration,
        hint: Option<Duration>,
        unit: f64,
    ) -> Option<Duration> {
        if attempt >= self.max_attempts {
            return None;
        }
        let wait = match hint {
            Some(asked) if asked > self.max_wait => return None,
            Some(asked) => {
                let spread = asked.mul_f64(0.3).min(Duration::from_secs(1));
                asked
                    .saturating_add(spread.mul_f64(unit))
                    .min(self.max_wait)
            }
            None => self
                .backoff(attempt)
                .mul_f64(0.7 + 0.6 * unit)
                .min(self.max_wait),
        };
        (spent.saturating_add(wait) <= self.budget).then_some(wait)
    }

    /// Nominal wait after `attempt` sends when the server names none: 1 s, 2 s, 4 s, up to `max_wait`.
    fn backoff(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(16);
        BACKOFF_BASE
            .saturating_mul(1 << doublings)
            .min(self.max_wait)
    }
}

/// Time source of the retry loop, replaced in tests so nothing really sleeps.
pub trait Pacer: Send + Sync {
    /// Wall clock, for wait headers that carry a date.
    fn now(&self) -> SystemTime;
    /// Monotonic time since a fixed origin, for the budget.
    fn monotonic(&self) -> Duration;
    /// Uniform in [0, 1).
    fn jitter(&self) -> f64;
    fn sleep(&self, wait: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

struct SystemPacer {
    origin: Instant,
}

impl Pacer for SystemPacer {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn monotonic(&self) -> Duration {
        self.origin.elapsed()
    }

    fn jitter(&self) -> f64 {
        rand::random::<f64>()
    }

    fn sleep(&self, wait: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(wait))
    }
}

/// The one HTTP client behind every Jira, Confluence and Bitbucket request.
#[derive(Clone)]
pub struct Http {
    client: Client,
    policy: RetryPolicy,
    pacer: Arc<dyn Pacer>,
}

impl Http {
    pub fn new(policy: RetryPolicy) -> ClientResult<Self> {
        let pacer = SystemPacer {
            origin: Instant::now(),
        };
        Self::with_pacer(policy, Arc::new(pacer))
    }

    pub fn with_pacer(policy: RetryPolicy, pacer: Arc<dyn Pacer>) -> ClientResult<Self> {
        Self::build(policy, pacer, HTTP_TIMEOUT)
    }

    #[cfg(test)]
    pub fn with_timeout(
        policy: RetryPolicy,
        pacer: Arc<dyn Pacer>,
        timeout: Duration,
    ) -> ClientResult<Self> {
        Self::build(policy, pacer, timeout)
    }

    fn build(policy: RetryPolicy, pacer: Arc<dyn Pacer>, timeout: Duration) -> ClientResult<Self> {
        let client = Client::builder()
            .timeout(timeout)
            .user_agent(concat!("atlassian-mcp/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ClientError::upstream(e.to_string()))?;
        Ok(Self {
            client,
            policy,
            pacer,
        })
    }

    pub fn get<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.client.get(url)
    }

    pub fn post<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.client.post(url)
    }

    pub fn put<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.client.put(url)
    }

    pub fn delete<U: IntoUrl>(&self, url: U) -> RequestBuilder {
        self.client.delete(url)
    }

    /// Waits through the pacer, so tests record the pause instead of sleeping.
    pub async fn pause(&self, wait: Duration) {
        self.pacer.sleep(wait).await;
    }

    /// Sends `req` and reads the whole response, resending per the policy. A body that cannot be cloned is sent once.
    pub async fn send(&self, upstream: Upstream, req: RequestBuilder) -> ClientResult<Reply> {
        let (_, built) = req.build_split();
        let original = built.map_err(|e| upstream.send_failed(&e))?;
        let (first, template) = match original.try_clone() {
            Some(copy) => (copy, Some(original)),
            None => (original, None),
        };
        self.run(upstream, first, move || {
            template.as_ref().and_then(Request::try_clone)
        })
        .await
    }

    /// Like `send` for a body that cannot be cloned (multipart): `build` makes a fresh request for every attempt.
    pub async fn send_rebuilt(
        &self,
        upstream: Upstream,
        mut build: impl FnMut() -> ClientResult<RequestBuilder>,
    ) -> ClientResult<Reply> {
        let first = build()?.build().map_err(|e| upstream.send_failed(&e))?;
        self.run(upstream, first, move || build().ok()?.build().ok())
            .await
    }

    async fn run(
        &self,
        upstream: Upstream,
        first: Request,
        mut again: impl FnMut() -> Option<Request>,
    ) -> ClientResult<Reply> {
        let method = first.method().clone();
        let started = self.pacer.monotonic();
        let mut request = first;
        let mut attempt = 1u32;
        let mut unconfirmed = None;
        loop {
            let outcome = self.exchange(request).await;
            let spent = self.pacer.monotonic().saturating_sub(started);
            let status = outcome.as_ref().ok().map(|(status, ..)| *status);
            let hint = match &outcome {
                Ok((status, headers, _)) => server_wait(*status, headers, self.pacer.now()),
                Err(_) => None,
            };
            let next = retry_reason(&method, &outcome, hint).and_then(|reason| {
                let wait = self
                    .policy
                    .next_wait(attempt, spent, hint, self.pacer.jitter())?;
                Some((reason, wait, again()?))
            });
            let Some((reason, wait, fresh)) = next else {
                return self.finish(upstream, &method, outcome, attempt, hint, unconfirmed);
            };
            if reason != Reason::RateLimited && method != Method::GET && method != Method::HEAD {
                unconfirmed.get_or_insert_with(|| describe_failure(&outcome));
            }
            tracing::warn!(
                upstream = upstream.name,
                %method,
                reason = reason.as_str(),
                status = status.map(|s| s.as_u16()),
                attempt,
                wait_ms = wait.as_millis() as u64,
                "upstream request will be retried"
            );
            self.pacer.sleep(wait).await;
            attempt += 1;
            request = fresh;
        }
    }

    async fn exchange(&self, request: Request) -> Exchange {
        let response = self.client.execute(request).await.map_err(Failure::Send)?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.bytes().await.map_err(Failure::Read)?;
        Ok((status, headers, body))
    }

    fn finish(
        &self,
        upstream: Upstream,
        method: &Method,
        outcome: Exchange,
        attempts: u32,
        hint: Option<Duration>,
        unconfirmed: Option<String>,
    ) -> ClientResult<Reply> {
        let (status, headers, body) = match outcome {
            Ok(parts) => parts,
            Err(failure) => {
                let mut message = match failure {
                    Failure::Send(e) => upstream.send_failure(&e),
                    Failure::Read(e) => format!("Failed to read {} response: {e}", upstream.name),
                };
                if let Some(earlier) = &unconfirmed {
                    message.push_str(&format!(" ({})", unconfirmed_note(earlier)));
                }
                return Err(ClientError::upstream(message));
            }
        };
        let rate_limit = (status == StatusCode::TOO_MANY_REQUESTS).then(|| RateLimit {
            attempts,
            retry_after: hint.unwrap_or_else(|| self.policy.backoff(attempts)),
            named_by_server: hint.is_some(),
        });
        if let Some(limit) = &rate_limit {
            tracing::warn!(
                upstream = upstream.name,
                %method,
                attempts,
                retry_after_s = limit.retry_after.as_secs(),
                "upstream rate limit not cleared, giving up"
            );
        }
        Ok(Reply {
            status,
            headers,
            body,
            upstream,
            rate_limit,
            unconfirmed,
        })
    }
}

impl Upstream {
    fn send_failure(&self, e: &reqwest::Error) -> String {
        format!("{} failed: {e}", self.action)
    }

    fn send_failed(&self, e: &reqwest::Error) -> ClientError {
        ClientError::upstream(self.send_failure(e))
    }
}

type Exchange = Result<(StatusCode, HeaderMap, Bytes), Failure>;

enum Failure {
    /// No response arrived.
    Send(reqwest::Error),
    /// The response body broke off.
    Read(reqwest::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    RateLimited,
    Unavailable,
    Disconnected,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate limited",
            Self::Unavailable => "upstream unavailable",
            Self::Disconnected => "connection failed",
        }
    }
}

/// Why an outcome may be sent again, or `None` when it is final. A method that is not repeatable
/// (POST) is resent only after a 429 that names its wait, never after a failure that may have been applied.
fn retry_reason(method: &Method, outcome: &Exchange, hint: Option<Duration>) -> Option<Reason> {
    let repeatable = matches!(
        *method,
        Method::GET | Method::HEAD | Method::PUT | Method::DELETE
    );
    match outcome {
        Ok((StatusCode::TOO_MANY_REQUESTS, ..)) if repeatable || hint.is_some() => {
            Some(Reason::RateLimited)
        }
        Ok((
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT,
            ..,
        )) if repeatable => Some(Reason::Unavailable),
        Err(Failure::Send(e) | Failure::Read(e)) if repeatable && is_broken_connection(e) => {
            Some(Reason::Disconnected)
        }
        _ => None,
    }
}

fn unconfirmed_note(earlier: &str) -> String {
    format!("an earlier attempt failed with {earlier} and may have been applied")
}

fn describe_failure(outcome: &Exchange) -> String {
    match outcome {
        Ok((status, ..)) => status.to_string(),
        Err(_) => "a connection error".to_string(),
    }
}

/// A timeout is left out: resending a request that already took the full timeout would stall the caller.
fn is_broken_connection(e: &reqwest::Error) -> bool {
    !e.is_timeout() && (e.is_connect() || e.is_request() || e.is_body() || e.is_decode())
}

/// The wait a response asks for: `Retry-After` (seconds or HTTP-date), else on a 429 `X-RateLimit-Reset` (ISO 8601).
/// Dates are measured from the response's own `Date` when it has one; zero or a past date becomes one second.
fn server_wait(status: StatusCode, headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
    };
    let reference = text(DATE.as_str())
        .and_then(parse_http_date)
        .unwrap_or_else(|| epoch_seconds(now));
    let until = |at: i64| u64::try_from(at - reference).unwrap_or(0);
    let reset = || {
        let limited = status == StatusCode::TOO_MANY_REQUESTS;
        text(RATE_LIMIT_RESET)
            .filter(|_| limited)
            .and_then(parse_iso8601)
            .map(until)
    };
    let seconds = text(RETRY_AFTER.as_str())
        .and_then(|v| parse_delay_seconds(v).or_else(|| parse_http_date(v).map(until)))
        .or_else(reset)?;
    Some(Duration::from_secs(seconds.clamp(1, LONGEST_HINT_SECONDS)))
}

fn epoch_seconds(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Whole seconds, rounded up; accepts a decimal such as `1.5`.
fn parse_delay_seconds(v: &str) -> Option<u64> {
    if let Ok(secs) = v.parse::<u64>() {
        return Some(secs);
    }
    let secs = v.parse::<f64>().ok()?;
    (secs.is_finite() && secs >= 0.0).then(|| secs.ceil() as u64)
}

/// Seconds since the epoch for any of the three HTTP-date forms (IMF-fixdate, RFC 850, asctime).
fn parse_http_date(v: &str) -> Option<i64> {
    let (mut day, mut month, mut year, mut clock) = (None, None, None, None);
    for token in v.split([' ', ',', '-']).filter(|t| !t.is_empty()) {
        if token.contains(':') {
            clock = Some(parse_clock(token)?);
        } else if let Ok(n) = token.parse::<i64>() {
            if day.is_none() {
                day = Some(n);
            } else if year.is_none() {
                year = Some(match token.len() {
                    2 if n < 70 => 2000 + n,
                    2 => 1900 + n,
                    _ => n,
                });
            } else {
                return None;
            }
        } else if let Some(m) = month_number(token) {
            month = Some(m);
        }
    }
    timestamp(year?, month?, day?, clock?)
}

/// Seconds since the epoch for `2025-10-08T15:00:00Z`; seconds and fractions are optional, offsets are honoured.
fn parse_iso8601(v: &str) -> Option<i64> {
    let (date, rest) = v.split_once(['T', 't', ' '])?;
    let mut ymd = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let (clock, offset) = match rest.strip_suffix(['Z', 'z']) {
        Some(clock) => (clock, 0),
        None => {
            let (clock, zone) = rest.split_at(rest.rfind(['+', '-'])?);
            (clock, parse_offset(zone)?)
        }
    };
    let clock = parse_clock(clock.split('.').next()?)?;
    Some(timestamp(year, month, day, clock)? - offset)
}

/// `HH:MM` or `HH:MM:SS` as seconds of the day.
fn parse_clock(v: &str) -> Option<i64> {
    let mut parts = v.split(':').map(|p| p.parse::<i64>().ok());
    let (h, m) = (parts.next()??, parts.next()??);
    let s = parts.next().unwrap_or(Some(0))?;
    let valid = parts.next().is_none()
        && (0..24).contains(&h)
        && (0..60).contains(&m)
        && (0..=60).contains(&s);
    valid.then_some(h * 3600 + m * 60 + s)
}

/// `+02:00`, `-0530` or `+02` as seconds east of UTC.
fn parse_offset(v: &str) -> Option<i64> {
    let sign = if v.starts_with('-') { -1 } else { 1 };
    let digits: String = v[1..].chars().filter(|c| *c != ':').collect();
    if !matches!(digits.len(), 2 | 4) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i64 = digits[..2].parse().ok()?;
    let minutes: i64 = digits.get(2..4).map_or(Some(0), |m| m.parse().ok())?;
    Some(sign * (hours * 3600 + minutes * 60))
}

fn month_number(token: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let name = token.get(..3)?.to_ascii_lowercase();
    MONTHS.iter().position(|m| *m == name).map(|i| i as i64 + 1)
}

fn timestamp(year: i64, month: i64, day: i64, clock: i64) -> Option<i64> {
    let valid = (1..=9999).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day);
    valid.then(|| days_from_civil(year, month, day) * 86_400 + clock)
}

/// Days from 1970-01-01 to a Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// A response read to the end, whatever its status.
#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    upstream: Upstream,
    rate_limit: Option<RateLimit>,
    /// How an earlier attempt of a PUT or DELETE failed, when it may have been applied all the same.
    unconfirmed: Option<String>,
}

/// Set on a final 429: how many sends were made and how long the caller should stay away.
#[derive(Debug)]
struct RateLimit {
    attempts: u32,
    retry_after: Duration,
    named_by_server: bool,
}

impl Reply {
    /// The body of a 2xx reply; any other status becomes the upstream error, status first.
    pub fn success(self) -> ClientResult<Bytes> {
        if self.status.is_success() {
            return Ok(self.body);
        }
        let mut message = format!(
            "{} returned {}: {}",
            self.upstream.name,
            self.status,
            String::from_utf8_lossy(&self.body)
        );
        let seconds = self
            .rate_limit
            .as_ref()
            .map(|limit| limit.retry_after.as_secs_f64().ceil().max(1.0) as u64);
        let mut notes = Vec::new();
        if let (Some(limit), Some(seconds)) = (&self.rate_limit, seconds) {
            notes.push(limit.note(seconds));
        }
        if let Some(earlier) = &self.unconfirmed {
            notes.push(unconfirmed_note(earlier));
        }
        if !notes.is_empty() {
            message.push_str(&format!(" ({})", notes.join("; ")));
        }
        match (&self.rate_limit, seconds) {
            (Some(limit), Some(retry_after_seconds)) => Err(ClientError::RateLimited {
                message,
                retry_after_seconds,
                named_by_server: limit.named_by_server,
            }),
            _ => Err(ClientError::upstream(message)),
        }
    }
}

impl RateLimit {
    fn note(&self, seconds: u64) -> String {
        let attempts = plural(u64::from(self.attempts), "attempt");
        let wait = plural(seconds, "second");
        if self.named_by_server {
            format!("rate limited after {attempts}; retry after {wait}")
        } else {
            format!("rate limited after {attempts}; no retry time given, wait at least {wait}")
        }
    }
}

fn plural(n: u64, unit: &str) -> String {
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

/// Test double for `Pacer`: records every wait instead of sleeping.
#[cfg(test)]
pub mod testing {
    use std::sync::Mutex;

    use super::*;

    pub struct RecordingPacer {
        pub now: SystemTime,
        pub jitter: f64,
        /// Time each exchange appears to take: the clock moves by this much on every read.
        pub exchange_cost: Duration,
        clock: Mutex<Duration>,
        sleeps: Mutex<Vec<Duration>>,
    }

    impl RecordingPacer {
        pub fn new(jitter: f64) -> Self {
            Self {
                now: UNIX_EPOCH + Duration::from_secs(1_800_000_000),
                jitter,
                exchange_cost: Duration::ZERO,
                clock: Mutex::new(Duration::ZERO),
                sleeps: Mutex::new(Vec::new()),
            }
        }

        pub fn sleeps(&self) -> Vec<Duration> {
            self.sleeps.lock().expect("pacer lock").clone()
        }
    }

    impl Pacer for RecordingPacer {
        fn now(&self) -> SystemTime {
            self.now
        }

        fn monotonic(&self) -> Duration {
            let mut clock = self.clock.lock().expect("pacer lock");
            let reading = *clock;
            *clock += self.exchange_cost;
            reading
        }

        fn jitter(&self) -> f64 {
            self.jitter
        }

        fn sleep(&self, wait: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            *self.clock.lock().expect("pacer lock") += wait;
            self.sleeps.lock().expect("pacer lock").push(wait);
            Box::pin(std::future::ready(()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const LIMITED: StatusCode = StatusCode::TOO_MANY_REQUESTS;

    fn policy() -> RetryPolicy {
        RetryPolicy::default()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().expect("header value"));
        }
        map
    }

    fn at(epoch: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(epoch)
    }

    #[test]
    fn defaults_are_four_attempts_twenty_seconds_a_wait_forty_in_all() {
        assert_eq!(
            policy(),
            RetryPolicy {
                max_attempts: 4,
                max_wait: 20 * SECOND,
                budget: 40 * SECOND,
            }
        );
    }

    #[test]
    fn http_date_parses_all_three_forms() {
        for form in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(parse_http_date(form), Some(784_111_777), "{form}");
        }
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2000 12:00:00 GMT"),
            Some(951_825_600)
        );
        assert_eq!(
            parse_http_date("Wed, 02 Dec 2026 15:00:00 GMT"),
            Some(1_796_223_600)
        );
    }

    #[test]
    fn http_date_rejects_junk() {
        for junk in [
            "",
            "soon",
            "12",
            "Sun, 06 Nov 1994",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 32 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 25:49:37 GMT",
            "Sun, 06 Nov 1994 1994 08:49:37 GMT",
        ] {
            assert_eq!(parse_http_date(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn iso8601_parses_documented_and_offset_forms() {
        assert_eq!(parse_iso8601("2025-10-08T15:00:00Z"), Some(1_759_935_600));
        assert_eq!(parse_iso8601("2025-10-08T15:00Z"), Some(1_759_935_600));
        assert_eq!(
            parse_iso8601("2025-10-08T15:00:00.250Z"),
            Some(1_759_935_600)
        );
        assert_eq!(
            parse_iso8601("2025-10-08T17:00:00+02:00"),
            Some(1_759_935_600)
        );
        assert_eq!(
            parse_iso8601("2025-10-08T09:30:00-0530"),
            Some(1_759_935_600)
        );
        assert_eq!(parse_iso8601("2025-10-08 15:00:00Z"), Some(1_759_935_600));
    }

    #[test]
    fn iso8601_rejects_junk() {
        for junk in [
            "",
            "1759935600",
            "2025-10-08",
            "2025-10-08T15:00:00",
            "2025-13-08T15:00:00Z",
            "2025-10-08T15:61:00Z",
            "2025-10-08T15:00:00+2",
            "2025-10-08T15:00:00+ab:00",
        ] {
            assert_eq!(parse_iso8601(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn server_wait_reads_retry_after_seconds() {
        let now = at(0);
        assert_eq!(
            server_wait(LIMITED, &headers(&[("retry-after", "7")]), now),
            Some(7 * SECOND)
        );
        assert_eq!(
            server_wait(LIMITED, &headers(&[("retry-after", " 1847 ")]), now),
            Some(1847 * SECOND)
        );
        assert_eq!(
            server_wait(LIMITED, &headers(&[("retry-after", "1.2")]), now),
            Some(2 * SECOND)
        );
        assert_eq!(
            server_wait(LIMITED, &headers(&[("retry-after", "0")]), now),
            Some(SECOND)
        );
    }

    #[test]
    fn server_wait_measures_a_date_from_the_response_date() {
        let h = headers(&[
            ("date", "Wed, 02 Dec 2026 15:00:00 GMT"),
            ("retry-after", "Wed, 02 Dec 2026 15:00:09 GMT"),
        ]);
        assert_eq!(server_wait(LIMITED, &h, at(0)), Some(9 * SECOND));
    }

    #[test]
    fn server_wait_measures_a_date_from_the_clock_without_a_response_date() {
        let h = headers(&[("retry-after", "Wed, 02 Dec 2026 15:00:09 GMT")]);
        assert_eq!(
            server_wait(LIMITED, &h, at(1_796_223_600)),
            Some(9 * SECOND)
        );
    }

    #[test]
    fn server_wait_falls_back_to_rate_limit_reset() {
        let h = headers(&[
            ("date", "Wed, 08 Oct 2025 14:59:48 GMT"),
            ("x-ratelimit-reset", "2025-10-08T15:00:00Z"),
        ]);
        assert_eq!(server_wait(LIMITED, &h, at(0)), Some(12 * SECOND));
    }

    #[test]
    fn server_wait_prefers_retry_after_over_rate_limit_reset() {
        let h = headers(&[
            ("date", "Wed, 08 Oct 2025 14:59:48 GMT"),
            ("retry-after", "3"),
            ("x-ratelimit-reset", "2025-10-08T15:00:00Z"),
        ]);
        assert_eq!(server_wait(LIMITED, &h, at(0)), Some(3 * SECOND));
    }

    #[test]
    fn server_wait_skips_an_unreadable_retry_after() {
        let h = headers(&[
            ("date", "Wed, 08 Oct 2025 14:59:48 GMT"),
            ("retry-after", "soon"),
            ("x-ratelimit-reset", "2025-10-08T15:00:00Z"),
        ]);
        assert_eq!(server_wait(LIMITED, &h, at(0)), Some(12 * SECOND));
    }

    #[test]
    fn server_wait_turns_a_past_date_into_one_second() {
        let now = at(1_796_223_600);
        let past = headers(&[("retry-after", "Wed, 02 Dec 2026 14:00:00 GMT")]);
        assert_eq!(server_wait(LIMITED, &past, now), Some(SECOND));
        let reset = headers(&[("x-ratelimit-reset", "2026-12-02T14:59:59Z")]);
        assert_eq!(server_wait(LIMITED, &reset, now), Some(SECOND));
    }

    #[test]
    fn rate_limit_reset_counts_only_on_a_429() {
        let h = headers(&[
            ("date", "Wed, 08 Oct 2025 14:59:48 GMT"),
            ("x-ratelimit-reset", "2025-10-08T15:00:00Z"),
        ]);
        for status in [502, 503, 504] {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(server_wait(status, &h, at(0)), None, "{status}");
        }
        let both = headers(&[
            ("retry-after", "4"),
            ("x-ratelimit-reset", "2099-01-01T00:00:00Z"),
        ]);
        assert_eq!(
            server_wait(StatusCode::SERVICE_UNAVAILABLE, &both, at(0)),
            Some(4 * SECOND)
        );
    }

    #[test]
    fn an_absurd_wait_is_held_to_a_year() {
        let now = at(0);
        for value in ["1e30", "18446744073709551615"] {
            assert_eq!(
                server_wait(LIMITED, &headers(&[("retry-after", value)]), now),
                Some(Duration::from_secs(366 * 86_400)),
                "{value}"
            );
        }
    }

    #[test]
    fn next_wait_survives_the_largest_durations() {
        let p = RetryPolicy {
            max_attempts: 4,
            max_wait: Duration::MAX,
            budget: Duration::MAX,
        };
        for unit in [0.0, 1.0] {
            assert_eq!(
                p.next_wait(1, SECOND, Some(Duration::MAX), unit),
                Some(Duration::MAX),
                "{unit}"
            );
        }
    }

    #[test]
    fn server_wait_is_none_without_a_usable_header() {
        let now = at(1_796_223_600);
        assert_eq!(server_wait(LIMITED, &HeaderMap::new(), now), None);
        assert_eq!(
            server_wait(LIMITED, &headers(&[("retry-after", "-5")]), now),
            None
        );
        assert_eq!(
            server_wait(LIMITED, &headers(&[("retry-after", "soon")]), now),
            None
        );
        let reset = headers(&[("x-ratelimit-reset", "1796223609")]);
        assert_eq!(server_wait(LIMITED, &reset, now), None);
        let beta = headers(&[("beta-retry-after", "30")]);
        assert_eq!(server_wait(LIMITED, &beta, now), None);
    }

    #[test]
    fn backoff_doubles_from_one_second_up_to_the_cap() {
        let p = policy();
        let nominal: Vec<Duration> = (1..=7).map(|attempt| p.backoff(attempt)).collect();
        assert_eq!(
            nominal,
            [1, 2, 4, 8, 16, 20, 20].map(Duration::from_secs).to_vec()
        );
        assert_eq!(p.backoff(u32::MAX), 20 * SECOND);
    }

    #[test]
    fn next_wait_without_a_hint_is_jittered_backoff() {
        let p = policy();
        assert_eq!(p.next_wait(1, Duration::ZERO, None, 0.5), Some(SECOND));
        assert_eq!(p.next_wait(2, SECOND, None, 0.5), Some(2 * SECOND));
        assert_eq!(p.next_wait(3, 3 * SECOND, None, 0.5), Some(4 * SECOND));
        assert_eq!(
            p.next_wait(1, Duration::ZERO, None, 0.0),
            Some(Duration::from_millis(700))
        );
        let high = p.next_wait(1, Duration::ZERO, None, 0.999_999).unwrap();
        assert!(high > Duration::from_millis(1299) && high < Duration::from_millis(1300));
    }

    #[test]
    fn next_wait_never_undercuts_the_server() {
        let p = policy();
        assert_eq!(
            p.next_wait(1, Duration::ZERO, Some(SECOND), 0.0),
            Some(SECOND)
        );
        assert_eq!(
            p.next_wait(1, Duration::ZERO, Some(SECOND), 0.5),
            Some(Duration::from_millis(1150))
        );
        assert_eq!(
            p.next_wait(1, Duration::ZERO, Some(10 * SECOND), 0.5),
            Some(Duration::from_millis(10_500))
        );
        assert_eq!(
            p.next_wait(1, Duration::ZERO, Some(20 * SECOND), 0.9),
            Some(20 * SECOND)
        );
    }

    #[test]
    fn next_wait_stops_at_the_attempt_limit() {
        let p = policy();
        assert_eq!(
            p.next_wait(3, Duration::ZERO, Some(SECOND), 0.0),
            Some(SECOND)
        );
        assert_eq!(p.next_wait(4, Duration::ZERO, Some(SECOND), 0.0), None);
        assert_eq!(p.next_wait(5, Duration::ZERO, None, 0.0), None);
        let single = RetryPolicy {
            max_attempts: 1,
            ..policy()
        };
        assert_eq!(single.next_wait(1, Duration::ZERO, Some(SECOND), 0.0), None);
        assert_eq!(single.next_wait(1, Duration::ZERO, None, 0.0), None);
    }

    #[test]
    fn next_wait_fails_fast_above_the_single_wait_cap() {
        let p = policy();
        assert_eq!(
            p.next_wait(1, Duration::ZERO, Some(20 * SECOND), 0.0),
            Some(20 * SECOND)
        );
        assert_eq!(
            p.next_wait(1, Duration::ZERO, Some(Duration::from_millis(20_001)), 0.0),
            None
        );
        assert_eq!(
            p.next_wait(1, Duration::ZERO, Some(1847 * SECOND), 0.0),
            None
        );
    }

    #[test]
    fn next_wait_stops_when_the_budget_is_spent() {
        let p = policy();
        assert_eq!(
            p.next_wait(2, 25 * SECOND, Some(15 * SECOND), 0.0),
            Some(15 * SECOND)
        );
        assert_eq!(p.next_wait(2, 26 * SECOND, Some(15 * SECOND), 0.0), None);
        assert_eq!(p.next_wait(2, 39 * SECOND, None, 0.5), None);
        assert_eq!(p.next_wait(1, 60 * SECOND, None, 0.0), None);
    }

    fn reply(status: u16) -> Exchange {
        Ok((
            StatusCode::from_u16(status).unwrap(),
            HeaderMap::new(),
            Bytes::new(),
        ))
    }

    #[test]
    fn only_repeatable_methods_retry_gateway_errors() {
        for method in [Method::GET, Method::HEAD, Method::PUT, Method::DELETE] {
            for status in [502, 503, 504] {
                assert_eq!(
                    retry_reason(&method, &reply(status), None),
                    Some(Reason::Unavailable),
                    "{method} {status}"
                );
            }
            for status in [200, 400, 401, 403, 404, 409, 500, 501] {
                assert_eq!(
                    retry_reason(&method, &reply(status), None),
                    None,
                    "{method} {status}"
                );
            }
        }
        for method in [Method::POST, Method::PATCH] {
            for status in [500, 502, 503, 504] {
                assert_eq!(
                    retry_reason(&method, &reply(status), Some(SECOND)),
                    None,
                    "{method} {status}"
                );
            }
        }
    }

    #[test]
    fn a_429_that_names_its_wait_is_retried_for_every_method() {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::DELETE,
            Method::POST,
            Method::PATCH,
        ] {
            assert_eq!(
                retry_reason(&method, &reply(429), Some(SECOND)),
                Some(Reason::RateLimited),
                "{method}"
            );
        }
    }

    #[test]
    fn a_429_without_a_wait_is_retried_for_repeatable_methods_only() {
        for method in [Method::GET, Method::HEAD, Method::PUT, Method::DELETE] {
            assert_eq!(
                retry_reason(&method, &reply(429), None),
                Some(Reason::RateLimited),
                "{method}"
            );
        }
        for method in [Method::POST, Method::PATCH] {
            assert_eq!(retry_reason(&method, &reply(429), None), None, "{method}");
        }
    }

    fn limited_reply(rate_limit: Option<RateLimit>, status: u16) -> Reply {
        Reply {
            status: StatusCode::from_u16(status).unwrap(),
            headers: HeaderMap::new(),
            body: Bytes::from_static(b"slow down"),
            upstream: JIRA,
            rate_limit,
            unconfirmed: None,
        }
    }

    #[test]
    fn success_returns_the_body_of_a_2xx() {
        let reply = limited_reply(None, 201);
        assert_eq!(reply.success(), Ok(Bytes::from_static(b"slow down")));
    }

    #[test]
    fn success_turns_other_statuses_into_the_status_first_error() {
        assert_eq!(
            limited_reply(None, 503).success(),
            Err(ClientError::upstream(
                "Jira returned 503 Service Unavailable: slow down"
            ))
        );
    }

    #[test]
    fn a_final_429_names_the_server_wait() {
        let limit = RateLimit {
            attempts: 4,
            retry_after: Duration::from_millis(1500),
            named_by_server: true,
        };
        assert_eq!(
            limited_reply(Some(limit), 429).success(),
            Err(ClientError::RateLimited {
                message: "Jira returned 429 Too Many Requests: slow down (rate limited after 4 attempts; retry after 2 seconds)".into(),
                retry_after_seconds: 2,
                named_by_server: true,
            })
        );
    }

    #[test]
    fn a_final_429_without_a_server_wait_says_so() {
        let limit = RateLimit {
            attempts: 1,
            retry_after: SECOND,
            named_by_server: false,
        };
        assert_eq!(
            limited_reply(Some(limit), 429).success(),
            Err(ClientError::RateLimited {
                message: "Jira returned 429 Too Many Requests: slow down (rate limited after 1 attempt; no retry time given, wait at least 1 second)".into(),
                retry_after_seconds: 1,
                named_by_server: false,
            })
        );
    }

    #[test]
    fn an_unconfirmed_earlier_attempt_is_named_in_the_error() {
        let mut reply = limited_reply(None, 404);
        reply.unconfirmed = Some("504 Gateway Timeout".into());
        assert_eq!(
            reply.success(),
            Err(ClientError::upstream(
                "Jira returned 404 Not Found: slow down (an earlier attempt failed with 504 Gateway Timeout and may have been applied)"
            ))
        );

        let limit = RateLimit {
            attempts: 3,
            retry_after: 5 * SECOND,
            named_by_server: true,
        };
        let mut reply = limited_reply(Some(limit), 429);
        reply.unconfirmed = Some("a connection error".into());
        assert_eq!(
            reply.success(),
            Err(ClientError::RateLimited {
                message: "Jira returned 429 Too Many Requests: slow down (rate limited after 3 attempts; retry after 5 seconds; an earlier attempt failed with a connection error and may have been applied)".into(),
                retry_after_seconds: 5,
                named_by_server: true,
            })
        );
    }

    fn system_pacer() -> SystemPacer {
        SystemPacer {
            origin: Instant::now(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn system_pacer_sleeps_for_the_given_wait() {
        let started = tokio::time::Instant::now();
        system_pacer().sleep(7 * SECOND).await;
        assert_eq!(started.elapsed(), 7 * SECOND);
    }

    #[test]
    fn system_pacer_jitter_stays_in_the_unit_interval() {
        let pacer = system_pacer();
        for _ in 0..1000 {
            let unit = pacer.jitter();
            assert!((0.0..1.0).contains(&unit), "{unit}");
        }
    }

    #[test]
    fn system_pacer_clock_does_not_run_backwards() {
        let pacer = system_pacer();
        let first = pacer.monotonic();
        assert!(pacer.monotonic() >= first);
    }
}
