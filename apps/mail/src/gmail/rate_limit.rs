//! Staying inside Gmail's quota: a client-side token bucket, one backoff
//! clock every request shares, and the reading of Google's error answers.
use super::GmailError;
use makepad_network::blocking_http::CancelToken;
use makepad_strict_json::{parse_depth, Value};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Quota units a second this client spends at most: 40% of Google's
/// 250 units per user per second.
pub const QUOTA_UNITS_PER_SECOND: f64 = 100.0;
/// Units that may be spent at once after a quiet period.
pub const QUOTA_BURST_UNITS: f64 = 50.0;
/// Tries of one call, the first included.
pub const MAX_ATTEMPTS: u32 = 4;
/// How long nothing is sent after Google reports the daily quota used up.
pub const DAILY_QUOTA_PAUSE: Duration = Duration::from_secs(15 * 60);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sleep for `total` in slices, so a cancel ends the wait within one slice.
pub fn sleep_cancellable(total: Duration, cancel: &CancelToken) -> Result<(), GmailError> {
    let until = Instant::now() + total;
    loop {
        if cancel.is_cancelled() {
            return Err(GmailError::Cancelled);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

impl Bucket {
    /// Take `units` at `now` when the bucket holds enough (a call above
    /// the capacity needs a full bucket); else the seconds until it does.
    fn take(&mut self, units: f64, rate: f64, capacity: f64, now: Instant) -> Option<f64> {
        let refill = now.duration_since(self.last_refill).as_secs_f64() * rate;
        self.tokens = (self.tokens + refill).min(capacity);
        self.last_refill = now;
        let needed = units.min(capacity);
        if self.tokens >= needed {
            self.tokens -= units;
            None
        } else {
            Some((needed - self.tokens) / rate)
        }
    }
}

/// A token bucket in Gmail quota units. A call larger than the burst (a
/// send costs 100) starts once the bucket is full and leaves it in debt, so
/// it is never starved and the calls after it wait for the refill.
pub struct QuotaLimiter {
    bucket: Mutex<Bucket>,
    rate: f64,
    capacity: f64,
}

impl Default for QuotaLimiter {
    fn default() -> Self {
        Self::new(QUOTA_UNITS_PER_SECOND, QUOTA_BURST_UNITS)
    }
}

impl QuotaLimiter {
    pub fn new(rate: f64, capacity: f64) -> Self {
        Self {
            bucket: Mutex::new(Bucket { tokens: capacity, last_refill: Instant::now() }),
            rate,
            capacity,
        }
    }
    pub fn acquire(&self, units: u32, cancel: &CancelToken) -> Result<(), GmailError> {
        loop {
            if cancel.is_cancelled() {
                return Err(GmailError::Cancelled);
            }
            // The lock is let go before the sleep.
            let wait = lock(&self.bucket).take(units as f64, self.rate, self.capacity, Instant::now());
            let Some(wait) = wait else { return Ok(()) };
            std::thread::sleep(Duration::from_secs_f64(wait.clamp(0.001, 0.05)));
        }
    }
}

/// One "not before" moment shared by every request of an account, so the
/// parallel readers pause together when Google asks one of them to wait.
pub struct BackoffPolicy {
    shared_until: Mutex<Option<Instant>>,
    /// Multiplies every delay; 1.0 outside tests.
    time_scale: f64,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self::with_time_scale(1.0)
    }
}

impl BackoffPolicy {
    pub fn with_time_scale(time_scale: f64) -> Self {
        Self { shared_until: Mutex::new(None), time_scale }
    }
    /// Wait until the shared pause has passed.
    pub fn wait_if_needed(&self, cancel: &CancelToken) -> Result<(), GmailError> {
        loop {
            let until = *lock(&self.shared_until);
            match until.map(|until| until.saturating_duration_since(Instant::now())) {
                Some(left) if !left.is_zero() => sleep_cancellable(left, cancel)?,
                _ => return Ok(()),
            }
        }
    }
    /// Pause every request for `delay` from now; a longer pause already set stays.
    pub fn pause_all(&self, delay: Duration) {
        let until = Instant::now() + delay.mul_f64(self.time_scale);
        let mut shared = lock(&self.shared_until);
        if shared.is_none_or(|current| current < until) {
            *shared = Some(until);
        }
    }
    pub fn is_active(&self) -> bool {
        lock(&self.shared_until).is_some_and(|until| until > Instant::now())
    }
}

/// A `Retry-After` value, as delta-seconds or an HTTP date, kept within
/// one second and five minutes.
pub fn parse_retry_after(header: &str, now_unix: i64) -> Option<Duration> {
    let header = header.trim();
    let seconds = if !header.is_empty() && header.bytes().all(|b| b.is_ascii_digit()) {
        header.parse::<i64>().unwrap_or(i64::MAX)
    } else {
        let at = crate::mime::parse_date(header);
        if at == 0 {
            return None;
        }
        at - now_unix
    };
    Some(Duration::from_secs(seconds.clamp(1, 300) as u64))
}

/// The wait before try `attempt + 1`: one second doubled per attempt up to
/// 64 s, spread by a factor in [0.75, 1.25], and never less than the
/// server's `Retry-After`.
pub fn next_delay(attempt: u32, retry_after: Option<Duration>, jitter_u64: u64) -> Duration {
    let base = Duration::from_secs(1u64 << attempt.min(6));
    let factor = 0.75 + 0.5 * (jitter_u64 as f64 / u64::MAX as f64);
    base.mul_f64(factor).max(retry_after.unwrap_or(Duration::ZERO))
}

/// A random spread for [`next_delay`]; a fixed middle value if the system
/// has no randomness to give.
pub fn jitter() -> u64 {
    let mut bytes = [0u8; 8];
    match makepad_network::os_random(&mut bytes) {
        Ok(()) => u64::from_le_bytes(bytes),
        Err(_) => u64::MAX / 2,
    }
}

/// What a failed Gmail response means for the call that got it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    /// 401: the access token was refused.
    Unauthorized,
    /// 404.
    NotFound,
    /// Rate limit or a server-side fault: wait and try again.
    Retryable,
    /// The daily quota is used up: pause, do not hammer.
    QuotaPause,
    /// Retrying cannot help; the text says what to do.
    Terminal(String),
}

/// Read Google's `{"error":{"code","message","errors":[{"reason"}]}}`.
pub fn classify_google_http_error(status: u16, body: &[u8]) -> ErrorClass {
    let parsed = parse_depth(body, 32).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let mut reasons: Vec<&str> = Vec::new();
    for list in ["errors", "details"] {
        for item in error.and_then(|e| e.get(list)).and_then(Value::as_arr).unwrap_or(&[]) {
            reasons.extend(item.get("reason").and_then(Value::as_str));
        }
    }
    reasons.extend(error.and_then(|e| e.get("status")).and_then(Value::as_str));
    let has = |wanted: &[&str]| reasons.iter().any(|reason| wanted.iter().any(|w| reason.eq_ignore_ascii_case(w)));
    let message: String = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    match status {
        401 => ErrorClass::Unauthorized,
        404 => ErrorClass::NotFound,
        429 | 500 | 502 | 503 | 504 => ErrorClass::Retryable,
        403 if has(&["rateLimitExceeded", "userRateLimitExceeded", "backendError"]) => ErrorClass::Retryable,
        403 if has(&["dailyLimitExceeded", "quotaExceeded"]) => ErrorClass::QuotaPause,
        403 if has(&["accessNotConfigured", "SERVICE_DISABLED"]) => ErrorClass::Terminal(
            "The Gmail API is not enabled for this Google Cloud project. Enable it in the Cloud Console, then try again.".into(),
        ),
        403 if has(&["insufficientPermissions", "ACCESS_TOKEN_SCOPE_INSUFFICIENT"]) => ErrorClass::Terminal(
            "Mail was not given permission to read and change Gmail. Sign out, sign in again and leave the Gmail box ticked.".into(),
        ),
        _ if message.is_empty() => ErrorClass::Terminal(format!("Gmail refused the request (HTTP {status})")),
        _ => ErrorClass::Terminal(format!("Gmail refused the request (HTTP {status}): {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn google_error(reason: &str) -> Vec<u8> {
        format!(r#"{{"error":{{"code":403,"message":"Refused","errors":[{{"domain":"usageLimits","reason":"{reason}","message":"Refused"}}]}}}}"#).into_bytes()
    }

    #[test]
    fn retry_after_and_error_classification() {
        assert_eq!(parse_retry_after("120", 0), Some(Duration::from_secs(120)), "delta seconds");
        assert_eq!(parse_retry_after(" 0 ", 0), Some(Duration::from_secs(1)), "at least a second");
        assert_eq!(parse_retry_after("99999", 0), Some(Duration::from_secs(300)), "at most five minutes");
        // Sun, 06 Nov 1994 08:49:37 GMT is 784111777.
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 784111777 - 30),
            Some(Duration::from_secs(30)),
            "an HTTP date"
        );
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 784111777 + 30),
            Some(Duration::from_secs(1)),
            "a date in the past"
        );
        assert_eq!(parse_retry_after("soon", 0), None);
        assert_eq!(parse_retry_after("", 0), None);

        assert_eq!(next_delay(0, None, 0), Duration::from_millis(750), "lowest spread");
        assert_eq!(next_delay(0, None, u64::MAX), Duration::from_millis(1250), "highest spread");
        assert_eq!(next_delay(3, None, 0), Duration::from_secs(6), "doubles per attempt");
        assert_eq!(next_delay(20, None, u64::MAX), Duration::from_secs(80), "capped at 64 s before the spread");
        assert_eq!(next_delay(0, Some(Duration::from_secs(9)), 0), Duration::from_secs(9), "Retry-After wins when longer");

        assert_eq!(classify_google_http_error(403, &google_error("rateLimitExceeded")), ErrorClass::Retryable);
        assert_eq!(classify_google_http_error(403, &google_error("userRateLimitExceeded")), ErrorClass::Retryable);
        assert_eq!(classify_google_http_error(403, &google_error("dailyLimitExceeded")), ErrorClass::QuotaPause);
        assert!(matches!(
            classify_google_http_error(403, &google_error("accessNotConfigured")),
            ErrorClass::Terminal(text) if text.contains("not enabled")
        ));
        assert!(matches!(
            classify_google_http_error(403, &google_error("insufficientPermissions")),
            ErrorClass::Terminal(text) if text.contains("permission")
        ));
        assert_eq!(classify_google_http_error(429, b""), ErrorClass::Retryable);
        assert_eq!(classify_google_http_error(503, b"<html>"), ErrorClass::Retryable);
        assert_eq!(classify_google_http_error(401, b"{}"), ErrorClass::Unauthorized);
        assert_eq!(classify_google_http_error(404, b"{}"), ErrorClass::NotFound);
        assert!(matches!(classify_google_http_error(400, b"not json"), ErrorClass::Terminal(_)));

        // 1000 units/s with a burst of 10, at one fixed moment: the burst
        // is free, the next call is told how long the refill takes.
        let now = Instant::now();
        let mut bucket = Bucket { tokens: 10.0, last_refill: now };
        assert_eq!(bucket.take(10.0, 1000.0, 10.0, now), None, "the burst is immediate");
        let wait = bucket.take(10.0, 1000.0, 10.0, now).expect("an empty bucket waits");
        assert!((wait - 0.010).abs() < 1e-9, "ten units at 1000 a second: {wait}");
        assert_eq!(bucket.take(10.0, 1000.0, 10.0, now + Duration::from_millis(11)), None, "granted once refilled");
        // On the real clock: 30 units through that bucket take 20 ms or more.
        let limiter = QuotaLimiter::new(1000.0, 10.0);
        let cancel = CancelToken::new();
        let began = Instant::now();
        limiter.acquire(10, &cancel).unwrap();
        limiter.acquire(10, &cancel).unwrap();
        limiter.acquire(10, &cancel).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(18), "later calls are paced: {:?}", began.elapsed());
        // A call above the burst runs once the bucket is full, then leaves a debt.
        let limiter = QuotaLimiter::new(1000.0, 10.0);
        limiter.acquire(40, &cancel).unwrap();
        let began = Instant::now();
        limiter.acquire(1, &cancel).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(25), "the debt is repaid first: {:?}", began.elapsed());

        let slow = QuotaLimiter::new(0.001, 1.0);
        slow.acquire(1, &cancel).unwrap();
        // The refill would take a quarter of an hour: only the cancel ends this.
        cancel.cancel();
        assert_eq!(slow.acquire(1, &cancel), Err(GmailError::Cancelled));

        let backoff = BackoffPolicy::with_time_scale(0.01);
        assert!(!backoff.is_active());
        backoff.pause_all(Duration::from_secs(3));
        assert!(backoff.is_active(), "every request now waits");
        let began = Instant::now();
        backoff.wait_if_needed(&CancelToken::new()).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(25) && !backoff.is_active());
        backoff.pause_all(Duration::from_secs(3000));
        assert_eq!(backoff.wait_if_needed(&cancel), Err(GmailError::Cancelled));
    }
}
