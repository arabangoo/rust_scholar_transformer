//! RSS/Atom 블로그 어댑터 — 구독형. 신뢰 소스의 피드 목록을 동시에 가져와 파싱하고,
//! 질의 키워드로 항목을 필터링한다(검색 API 가 아니라 관심 소스 기반 수집).


use crate::error::FetchError;
use crate::model::{Document, SearchQuery, SourceKind};
use crate::source::{RatePolicy, Source, SourceNote, SourceOutput};

use super::feed_common::feed_to_docs;


/// 구독 피드 하나. `reliability` 가 0 보다 크면 그 값을 authority 점수로 쓴다(0 이면 SourceKind 기본값).
#[derive(Debug, Clone)]
pub struct FeedSource {
    pub name: String,
    pub url: String,
    pub reliability: f64,
}

impl FeedSource {
    pub fn new(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self { name: name.into(), url: url.into(), reliability: 0.0 }
    }

    /// 이 피드의 신뢰도(0.0-1.0)를 지정한다.
    pub fn with_reliability(mut self, reliability: f64) -> Self {
        self.reliability = reliability;
        self
    }
}

/// 한 번에 동시에 받는 피드 수의 상한.
const MAX_PARALLEL_FEEDS: usize = 8;

/// 블로그/RSS 구독 어댑터.
pub struct RssSource {
    client: reqwest::Client,
    feeds: Vec<FeedSource>,
    language: Option<String>,
}

impl RssSource {
    pub fn new(feeds: Vec<FeedSource>) -> Self {
        Self { client: reqwest::Client::new(), feeds, language: None }
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    async fn fetch_one(&self, feed: &FeedSource, query: &SearchQuery) -> Result<Vec<Document>, FetchError> {
        let resp = self
            .client
            .get(&feed.url)
            .header(reqwest::header::USER_AGENT, super::http_retry::default_user_agent())
            .send()
            .await
            .map_err(|e| FetchError::Http(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(FetchError::Http(format!("RSS HTTP {}", resp.status().as_u16())));
        }
        let body = super::http_retry::read_text_capped(resp, "RSS", super::http_retry::DEFAULT_BODY_LIMIT).await?;
        feed_to_docs(
            body.as_bytes(),
            SourceKind::Blog,
            self.language.clone(),
            Some(&query.text),
            feed.reliability,
        )
    }
}

#[async_trait::async_trait]
impl Source for RssSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Blog
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Document>, FetchError> {
        Ok(self.search_with_notes(query).await?.docs)
    }

    /// 피드별 실패를 노트로 올린다. 일부만 실패하면 받은 문서와 함께 `Partial` 노트가 나가고,
    /// 전부 실패하면 에러다. 0.2.x 는 일부 실패를 조용히 버렸다.
    async fn search_with_notes(&self, query: &SearchQuery) -> Result<SourceOutput, FetchError> {
        if self.feeds.is_empty() {
            return Ok(SourceOutput::default());
        }

        // 피드들을 동시에 가져온다. 일부 피드 실패는 best-effort 로 건너뛰되, 전부 실패면 에러.
        // for 루프로 future 를 모아 join_all 한다(async 클로저는 HRTB 수명 추론에 걸림).
        let mut futs = Vec::with_capacity(self.feeds.len());
        for feed in &self.feeds {
            futs.push(self.fetch_one(feed, query));
        }
        // 한 번에 MAX_PARALLEL_FEEDS 개까지만 동시에 받는다(피드 수백 개가 한꺼번에 나가지 않게).
        // buffered 는 입력 순서를 보존하므로 결과 순서가 네트워크 완료 순서에 흔들리지 않는다.
        use futures::stream::StreamExt;
        let results: Vec<Result<Vec<Document>, FetchError>> =
            futures::stream::iter(futs).buffered(MAX_PARALLEL_FEEDS).collect().await;

        let mut docs = Vec::new();
        let mut notes = Vec::new();
        let mut ok = 0usize;
        for (feed, r) in self.feeds.iter().zip(results) {
            match r {
                Ok(mut ds) => {
                    ok += 1;
                    docs.append(&mut ds);
                }
                Err(e) => notes.push(SourceNote::partial(format!("feed '{}' ({}) failed: {e}", feed.name, feed.url))),
            }
        }
        if ok == 0 {
            return Err(FetchError::Http(format!(
                "all {} RSS feeds failed; first: {}",
                notes.len(),
                notes.first().map(|n| n.message.as_str()).unwrap_or("")
            )));
        }
        Ok(SourceOutput { docs, notes })
    }

    fn rate_policy(&self) -> RatePolicy {
        RatePolicy { min_interval_ms: 0, max_concurrency: self.feeds.len().max(1), daily_quota: None }
    }
}
