use std::time::Duration;

use crate::types::{HeaderMap, HeaderName};

const SHOULD_RETRY: HeaderName = HeaderName::from_static("x-should-retry");

const RETRY_AFTER_MS: HeaderName = HeaderName::from_static("retry-after-ms");

#[must_use]
pub fn should_retry(headers: &HeaderMap) -> Option<bool> {
    match headers.get(SHOULD_RETRY)?.as_bytes() {
        b"true" => Some(true),
        b"false" => Some(false),
        _ => None,
    }
}

pub const PATIENCE: Duration = Duration::from_secs(600);

#[must_use]
pub fn patient_delay(delay: Duration, waited: Duration, retries_left: u32) -> Duration {
    let share =
        PATIENCE.saturating_sub(waited) / 2_u32.checked_pow(retries_left).unwrap_or(u32::MAX);
    delay.max(share)
}

#[must_use]
pub const fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 429 | 500..=599)
}

#[must_use]
pub fn is_transient_auth_401(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let wrapped_retryable = [
        "status=429",
        "status=502",
        "status=503",
        "status=504",
        "status=529",
        "http 502",
        "http 503",
        "http 504",
        "error 502",
        "error 503",
        "error 504",
        r#""status":503"#,
        r#""status": 503"#,
        r#""code":503"#,
        r#""code": 503"#,
    ]
    .into_iter()
    .any(|code| lower.contains(code));
    let transient_message = [
        "too many concurrent requests",
        "service unavailable",
        "temporarily unavailable",
        "overloaded",
        "rate limit",
        "bad gateway",
        "gateway timeout",
        "upstream connect error",
        "upstream request timeout",
    ]
    .into_iter()
    .any(|phrase| lower.contains(phrase));
    wrapped_retryable || transient_message
}

#[must_use]
pub fn is_cloudflare_waf_html(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let is_html = lower.contains("<!doctype html") || lower.contains("<html");
    if !is_html {
        return false;
    }
    [
        "cf-ray",
        "cf_chl",
        "cloudflare",
        "cdn-cgi",
        "just a moment",
        "attention required",
        "challenge-platform",
        "checking your browser",
        "sorry, you have been blocked",
    ]
    .into_iter()
    .any(|marker| lower.contains(marker))
}

#[must_use]
pub fn retryable_status_with_body(status: u16, body: &str) -> bool {
    retryable_status(status)
        || (status == 401 && is_transient_auth_401(body))
        || (status == 403 && is_cloudflare_waf_html(body))
}

#[must_use]
pub const fn patient_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504 | 529)
}

#[must_use]
pub fn patient_status_with_body(status: u16, body: &str) -> bool {
    patient_status(status)
        || (status == 401 && is_transient_auth_401(body))
        || (status == 403 && is_cloudflare_waf_html(body))
}

#[must_use]
pub fn jittered_backoff(base_ms: u64, attempt: u32, cap_ms: u64) -> Duration {
    let shift = attempt.min(10);
    let raw = base_ms.saturating_mul(1u64 << shift).min(cap_ms);
    let mut entropy = [0u8; 2];
    let percent = if nanocode_platform::fill_random(&mut entropy).is_ok() {
        75 + u64::from(u16::from_le_bytes(entropy) % 51)
    } else {
        100 + u64::from((attempt.wrapping_mul(17)) % 26)
    };
    Duration::from_millis(raw.saturating_mul(percent) / 100)
}

#[must_use]
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    retry_after_ms(headers).or_else(|| {
        let seconds = headers
            .get(crate::types::header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .trim()
            .parse()
            .ok()?;
        Some(Duration::from_secs(seconds))
    })
}

#[must_use]
pub fn retry_after_ms(headers: &HeaderMap) -> Option<Duration> {
    let milliseconds: f64 = headers
        .get(RETRY_AFTER_MS)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Duration::try_from_secs_f64(milliseconds / 1000.0).ok()
}
