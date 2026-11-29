//! Google News RSS 어댑터 — 검색형. 무료·무키 경로(기존 구현에서 검증). 질의를 검색 URL 의
//! 쿼리 파라미터로 넘기고, 상류 검색 결과를 그대로 신뢰한다(클라이언트 키워드 필터 없음).

use crate::error::FetchError;
use crate::model::{Document, SearchQuery, SourceKind};
use crate::source::{RatePolicy, Source};

use super::feed_common::feed_to_docs;
use super::http_retry::default_user_agent;

const DEFAULT_BASE_URL: &str = "https://news.google.com/rss/search";

/// Google News RSS 검색 어댑터.
pub struct GoogleNewsSource {
    client: reqwest::Client,
    base_url: String,
    hl: String,
    gl: String,
    ceid: String,
    language: Option<String>,
    user_agent: String,
}

impl GoogleNewsSource {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: DEFAULT_BASE_URL.to_string(),
            hl: "en-US".to_string(),
            gl: "US".to_string(),
            ceid: "US:en".to_string(),
            language: Some("en".to_string()),
            user_agent: default_user_agent(),
        }
    }

    /// 베이스 URL 교체(테스트의 모킹 서버 등).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 언어·지역 설정(hl/gl/ceid + 정규화 언어 태그).
    pub fn with_locale(
        mut self,
        hl: impl Into<String>,
        gl: impl Into<String>,
        ceid: impl Into<String>,
        language: impl Into<String>,
    ) -> Self {
        self.hl = hl.into();
        self.gl = gl.into();
        self.ceid = ceid.into();
        self.language = Some(language.into());
        self
    }

    /// `"ko-KR"` 같은 로케일 태그 하나로 hl/gl/ceid/언어를 맞춘다. 형식이 아니면 그대로 둔다.
    pub fn with_locale_tag(self, tag: &str) -> Self {
        match locale_parts(tag) {
            Some((hl, gl, ceid, lang)) => self.with_locale(hl, gl, ceid, lang),
            None => self,
        }
    }

    /// User-Agent 교체(연락처를 넣을 때).
    pub fn with_user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }
}

/// `"ko-KR"` -> (hl `ko`, gl `KR`, ceid `KR:ko`, 언어 `ko`). 영어권만 hl 이 `en-US` 꼴이다.
fn locale_parts(tag: &str) -> Option<(String, String, String, String)> {
    let mut parts = tag.trim().split(['-', '_']);
    let lang = parts.next()?.to_lowercase();
    let region = parts.next()?.to_uppercase();
    if lang.is_empty() || region.is_empty() {
        return None;
    }
    let hl = if lang == "en" { format!("{lang}-{region}") } else { lang.clone() };
    Some((hl, region.clone(), format!("{region}:{lang}"), lang))
}

/// 기간 조건을 Google News 검색 연산자로 옮긴다(`after:YYYY-MM-DD`, `before:YYYY-MM-DD`).
fn dated_query(q: &SearchQuery) -> String {
    let (from, to) = q.effective_window(chrono::Utc::now());
    let mut text = q.text.trim().to_string();
    if let Some(f) = from {
        text.push_str(&format!(" after:{}", f.format("%Y-%m-%d")));
    }
    if let Some(t) = to {
        // before: 는 그날을 포함하지 않으므로 하루 뒤를 준다.
        text.push_str(&format!(" before:{}", (t + chrono::Duration::days(1)).format("%Y-%m-%d")));
    }
    text
}

impl Default for GoogleNewsSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Source for GoogleNewsSource {
    fn kind(&self) -> SourceKind {
        SourceKind::News
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Document>, FetchError> {
        if query.text.trim().is_empty() {
            return Err(FetchError::InvalidQuery("empty query text".to_string()));
        }
        let text = dated_query(query);
        let params = [
            ("q", text.as_str()),
            ("hl", self.hl.as_str()),
            ("gl", self.gl.as_str()),
            ("ceid", self.ceid.as_str()),
        ];
        let resp = self
            .client
            .get(&self.base_url)
            .header(reqwest::header::USER_AGENT, self.user_agent.as_str())
            .query(&params)
            .send()
            .await
            .map_err(|e| FetchError::Http(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(FetchError::Http(format!("Google News HTTP {}", resp.status().as_u16())));
        }
        let body = super::http_retry::read_text_capped(resp, "Google News", super::http_retry::DEFAULT_BODY_LIMIT).await?;
        // 검색형이라 클라이언트 키워드 필터 없음(None).
        feed_to_docs(body.as_bytes(), SourceKind::News, self.language.clone(), None, 0.0)
    }

    fn rate_policy(&self) -> RatePolicy {
        RatePolicy { min_interval_ms: 0, max_concurrency: 2, daily_quota: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_tag_maps_to_google_news_params() {
        assert_eq!(
            locale_parts("ko-KR"),
            Some(("ko".to_string(), "KR".to_string(), "KR:ko".to_string(), "ko".to_string()))
        );
        assert_eq!(locale_parts("en_gb").map(|p| p.0), Some("en-GB".to_string()));
        assert_eq!(locale_parts("korean"), None);
    }

    #[test]
    fn date_window_becomes_search_operators() {
        use chrono::TimeZone;
        let from = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let to = chrono::Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let q = SearchQuery::from_text("AI", 5).with_dates(Some(from), Some(to));
        assert_eq!(dated_query(&q), "AI after:2026-11-01 before:2026-11-21");
        assert_eq!(dated_query(&SearchQuery::from_text(" AI ", 5)), "AI");
    }
}
