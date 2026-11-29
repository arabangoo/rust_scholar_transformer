//! HTTP 재시도 공용 로직 — 429 는 Retry-After 를 따르고 없으면 지수 백오프로 다시 보낸다.
//!
//! 재시도 대기의 합은 **예산** 안에서만 쓴다. 0.2.x 의 arXiv 어댑터는 3초, 6초, 12초를 기다리게
//! 돼 있었는데 엔진의 소스별 타임아웃이 10초라, 두 번째 재시도 전에 소스가 통째로 타임아웃
//! 경고가 됐다. 예산을 넘는 대기가 필요하면 기다리지 않고 [`FetchError::RateLimit`] 으로 바로
//! 돌려준다. 호출자는 "한도에 걸렸다"와 "느렸다"를 구분할 수 있다.

use std::time::Duration;

use crate::error::FetchError;

/// 식별 가능한 기본 User-Agent. 버전은 패키지 버전에서 읽는다.
pub fn default_user_agent() -> String {
    format!(
        "rust_scholar_transformer/{} (+https://github.com/arabangoo/rust_scholar_transformer)",
        env!("CARGO_PKG_VERSION")
    )
}

/// 재시도 정책.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// 429 를 받았을 때 다시 보내는 최대 횟수.
    pub max_retries: u32,
    /// 지수 백오프의 첫 간격(Retry-After 가 없을 때).
    pub base_delay: Duration,
    /// 재시도 대기 합계의 상한. 엔진의 소스별 타임아웃보다 작아야 한다.
    pub budget: Duration,
}

impl RetryPolicy {
    pub const fn new(max_retries: u32, base_delay: Duration, budget: Duration) -> Self {
        Self { max_retries, base_delay, budget }
    }
}

/// `build` 가 만든 요청을 보내고, 429 면 정책대로 다시 보낸다. 성공(2xx) 응답만 돌려준다.
pub(crate) async fn send_with_retry<F>(
    name: &str,
    policy: RetryPolicy,
    build: F,
) -> Result<reqwest::Response, FetchError>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut attempt = 0u32;
    let mut waited = Duration::ZERO;
    loop {
        let resp = build().send().await.map_err(|e| FetchError::Http(e.to_string()))?;
        let status = resp.status();
        // status 를 본문 파싱 전에 먼저 본다(429 응답 HTML 을 본문으로 잘못 읽지 않게).
        if status.as_u16() == 429 {
            let wait = retry_after(&resp).unwrap_or_else(|| backoff(policy.base_delay, attempt));
            if attempt >= policy.max_retries || waited + wait > policy.budget {
                return Err(FetchError::RateLimit(format!(
                    "{name} HTTP 429 after {attempt} retries ({}ms waited; the next wait of {}ms exceeds the {}ms budget or the retry limit)",
                    waited.as_millis(),
                    wait.as_millis(),
                    policy.budget.as_millis()
                )));
            }
            attempt += 1;
            waited += wait;
            tokio::time::sleep(wait).await;
            continue;
        }
        if !status.is_success() {
            return Err(FetchError::Http(format!("{name} HTTP {}", status.as_u16())));
        }
        return Ok(resp);
    }
}

fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    let v = resp.headers().get(reqwest::header::RETRY_AFTER)?;
    parse_retry_after(v.to_str().ok()?, chrono::Utc::now())
}

/// Retry-After 는 초(`120`)나 HTTP 날짜(`Wed, 21 Oct 2026 07:28:00 GMT`)다. 지난 날짜면 0.
fn parse_retry_after(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let v = value.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = chrono::DateTime::parse_from_rfc2822(v).ok()?.with_timezone(&chrono::Utc);
    Some((when - now).to_std().unwrap_or(Duration::ZERO))
}

/// 응답 본문의 기본 상한(8MB). 검색 API 응답은 이보다 훨씬 작다.
pub(crate) const DEFAULT_BODY_LIMIT: usize = 8 * 1024 * 1024;

/// 본문을 `max_bytes` 까지만 읽어 문자열로 돌려준다. Content-Length 를 믿지 않고 받은 바이트를
/// 세며, 넘으면 더 받지 않고 에러를 낸다(잘못된 서버나 거대한 피드가 메모리를 먹지 않게).
pub(crate) async fn read_text_capped(
    mut resp: reqwest::Response,
    name: &str,
    max_bytes: usize,
) -> Result<String, FetchError> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| FetchError::Http(e.to_string()))? {
        if buf.len() + chunk.len() > max_bytes {
            return Err(FetchError::Http(format!("{name} response body exceeds {max_bytes} bytes")));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn backoff(base: Duration, attempt: u32) -> Duration {
    let factor = 1u32 << attempt.min(5);
    base.saturating_mul(factor).min(Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_carries_package_version() {
        assert!(default_user_agent().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_date() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 10, 21, 7, 28, 0).unwrap();
        assert_eq!(parse_retry_after(" 120 ", now), Some(Duration::from_secs(120)));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2026 07:28:30 GMT", now),
            Some(Duration::from_secs(30))
        );
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:00:00 GMT", now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(Duration::from_secs(2), 0), Duration::from_secs(2));
        assert_eq!(backoff(Duration::from_secs(2), 1), Duration::from_secs(4));
        assert_eq!(backoff(Duration::from_secs(20), 3), Duration::from_secs(30));
    }
}
