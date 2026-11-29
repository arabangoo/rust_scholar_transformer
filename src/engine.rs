//! Fan-out 오케스트레이터 — 등록된 소스들을 동시에 질의(소스별 rate limit 적용)하고, RRF 융합 +
//! 정체성/근접 중복제거 + 날짜 필터를 거쳐 상위 결과를 돌려준다. 한 소스가 느리거나 실패해도
//! [`SearchReport`] 의 경고로 남기고 나머지 결과는 살린다. 선택적으로 결과를 캐시한다.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use tokio::sync::Semaphore;

use crate::cache::Cache;
use crate::dedup;
use crate::error::{ConnectorWarning, SearchReport, WarningKind};
use crate::fusion::{self, DEFAULT_RRF_K};
use crate::model::{Document, SearchQuery, SourceKind};
use crate::ratelimit::MinIntervalLimiter;
use crate::source::Source;

/// 등록된 소스 + (선택) rate limiter + 소스별 동시 실행 상한.
struct Registered {
    source: Box<dyn Source>,
    limiter: Option<Arc<MinIntervalLimiter>>,
    /// 소스의 `RatePolicy.max_concurrency`. 엔진 하나를 여러 검색이 함께 쓸 때 이 소스로 나가는
    /// 동시 요청 수를 묶는다(arXiv 약관의 "연결 하나" 같은 조건).
    permits: Arc<Semaphore>,
}

pub struct Engine {
    sources: Vec<Registered>,
    max_concurrency: usize,
    timeout: Duration,
    cache: Option<Box<dyn Cache>>,
    near_dup_threshold: f64,
    weights: HashMap<SourceKind, f64>,
    /// 요청됐지만 설정이 없어 등록하지 못한 소스(키, 피드 목록 없음). 검색마다 경고로 나간다.
    unconfigured: Vec<(SourceKind, String)>,
}

impl Engine {
    pub fn new() -> Self {
        Self {
            sources: Vec::new(),
            max_concurrency: 8,
            timeout: Duration::from_secs(10),
            cache: None,
            near_dup_threshold: 0.7,
            weights: HashMap::new(),
            unconfigured: Vec::new(),
        }
    }

    /// 소스 어댑터를 등록한다. 소스의 rate_policy 에 최소 간격이 있으면 자동으로 limiter 를 달고,
    /// `max_concurrency` 만큼만 동시에 나가게 한다.
    pub fn register(&mut self, source: Box<dyn Source>) -> &mut Self {
        let policy = source.rate_policy();
        let limiter = if policy.min_interval_ms > 0 {
            Some(Arc::new(MinIntervalLimiter::from_millis(policy.min_interval_ms)))
        } else {
            None
        };
        let permits = Arc::new(Semaphore::new(policy.max_concurrency.max(1)));
        self.sources.push(Registered { source, limiter, permits });
        self
    }

    /// 요청됐지만 설정이 없어 돌릴 수 없는 소스를 적어 둔다. 검색 결과에 `Unconfigured` 경고로
    /// 실린다. 적지 않으면 호출자는 그 소스가 0건이었는지 애초에 안 돌았는지 알 수 없다.
    pub fn note_unconfigured(&mut self, kind: SourceKind, message: impl Into<String>) -> &mut Self {
        self.unconfigured.push((kind, message.into()));
        self
    }

    /// 소스별 timeout 을 설정한다.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 현재 소스별 timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// 결과 캐시를 단다(L1 메모리 또는 L2 디스크).
    pub fn with_cache(mut self, cache: Box<dyn Cache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// 근접중복 병합 임계값(0.0-1.0)을 설정한다. 높을수록 보수적(덜 병합).
    pub fn with_near_dup_threshold(mut self, threshold: f64) -> Self {
        self.near_dup_threshold = threshold;
        self
    }

    /// 순위 융합에서 한 소스의 가중치를 정한다(기본 1.0). 자세한 뜻은 [`fusion::fuse_weighted`].
    pub fn with_source_weight(mut self, kind: SourceKind, weight: f64) -> Self {
        self.weights.insert(kind, weight);
        self
    }

    /// 질의의 sources 와 교집합인 소스들을 동시 fan-out 한 뒤 RRF 융합 + 중복제거 + 날짜 필터를 거쳐
    /// 상위 limit 개를 돌려준다. 빈 sources 면 전체 대상.
    ///
    /// 캐시가 있으면 같은 질의의 결과를 돌려준다. **소스가 하나라도 실패한 결과는 캐시하지 않는다**
    /// (0건은 실패가 아니다). 일시적인 429 나 타임아웃이 TTL 동안 굳지 않게 하기 위해서다.
    pub async fn search(&self, query: SearchQuery) -> SearchReport {
        let key = self.cache_key(&query);
        if let Some(cache) = &self.cache {
            if let Some(hit) = cache.get(&key).await {
                return hit;
            }
        }

        // 질의 자체가 잘못됐으면 소스를 부르지 않는다.
        if let (Some(f), Some(t)) = (query.from_date, query.to_date) {
            if f > t {
                return SearchReport {
                    docs: Vec::new(),
                    warnings: vec![ConnectorWarning::new(
                        SourceKind::Web,
                        format!("invalid date range: from_date {f} is after to_date {t}"),
                    )],
                };
            }
        }

        let q = &query;
        let timeout = self.timeout;

        let selected = self
            .sources
            .iter()
            .enumerate()
            .filter(|(_, r)| query.sources.is_empty() || query.sources.contains(&r.source.kind()));

        let mut outcomes: Vec<_> = stream::iter(selected)
            .map(|(idx, r)| async move {
                let kind = r.source.kind();
                // 타임아웃은 이 소스에 쓰는 시간 전체다. 동시 실행 자리와 최소 간격을 기다리는 시간,
                // 재시도 대기, 통신과 본문 수신이 모두 들어간다.
                let res = tokio::time::timeout(timeout, async {
                    // 닫히지 않는 세마포어라 acquire 는 실패하지 않는다.
                    let _permit = r.permits.acquire().await;
                    if let Some(limiter) = &r.limiter {
                        limiter.acquire().await;
                    }
                    r.source.search_with_notes(q).await
                })
                .await;
                (idx, kind, res)
            })
            .buffer_unordered(self.max_concurrency)
            .collect()
            .await;
        // 네트워크 완료 순서가 대표 문서와 순위를 바꾸지 않게 등록 순서로 되돌린다.
        outcomes.sort_by_key(|(idx, _, _)| *idx);

        // 소스별 결과 순서를 보존(RRF 가 소스 내 순위를 쓴다). 부분 실패는 경고로.
        let mut per_source: Vec<(f64, Vec<Document>)> = Vec::new();
        let mut warnings: Vec<ConnectorWarning> = self
            .unconfigured
            .iter()
            .filter(|(k, _)| query.sources.is_empty() || query.sources.contains(k))
            .map(|(k, m)| ConnectorWarning::with_kind(*k, WarningKind::Unconfigured, m.clone()))
            .collect();
        for (_, kind, outcome) in outcomes {
            match outcome {
                Ok(Ok(out)) => {
                    // 0건은 실패가 아니지만 조용히 넘기면 "없었다"와 "안 돌았다"가 구분되지 않는다.
                    if out.docs.is_empty() {
                        warnings.push(ConnectorWarning::empty(kind));
                    }
                    for n in out.notes {
                        warnings.push(ConnectorWarning::with_kind(kind, n.kind, n.message));
                    }
                    per_source.push((self.weights.get(&kind).copied().unwrap_or(1.0), out.docs));
                }
                Ok(Err(e)) => warnings.push(ConnectorWarning::from_error(kind, &e)),
                Err(_elapsed) => warnings.push(ConnectorWarning::timeout(kind)),
            }
        }
        // 받기는 하지만 아직 쓰지 않는 요청은 조용히 무시하지 않고 알린다.
        if !query.expansions.is_empty() {
            warnings.push(ConnectorWarning::with_kind(
                SourceKind::Web,
                WarningKind::Notice,
                "query expansions are not implemented; only the original query was searched",
            ));
        }
        if query.include_content {
            warnings.push(ConnectorWarning::with_kind(
                SourceKind::Web,
                WarningKind::Notice,
                "include_content is not implemented; documents carry summaries only",
            ));
        }

        // RRF 융합(+정체성 병합) -> 근접중복 병합 -> 날짜 필터 -> top-K.
        let mut docs = fusion::fuse_weighted(per_source, DEFAULT_RRF_K);
        docs = dedup::near_dedup(docs, self.near_dup_threshold);
        let now = Utc::now();
        docs.retain(|d| passes_date_filter(d, &query, now));
        docs.truncate(query.limit);

        let report = SearchReport { docs, warnings };
        if let Some(cache) = &self.cache {
            if !report.warnings.iter().any(ConnectorWarning::is_failure) {
                cache.put(key, report.clone()).await;
            }
        }
        report
    }

    /// 캐시 키 = 쿼리 텍스트(앞뒤 공백만 정리, 대소문자 보존) + 정렬된 소스 종류 + limit + 정렬 +
    /// 날짜 조건 + 언어 + 본문·확장 요청 + 소스 가중치 + 랭킹 정책 버전. 자격증명은 넣지 않는다.
    fn cache_key(&self, q: &SearchQuery) -> String {
        let mut kinds: Vec<String> = q.sources.iter().map(|k| format!("{k:?}")).collect();
        kinds.sort();
        let mut weights: Vec<String> = self.weights.iter().map(|(k, w)| format!("{k:?}={w}")).collect();
        weights.sort();
        format!(
            "v3|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{}|{:?}|{}",
            q.text.trim(),
            kinds.join(","),
            q.limit,
            q.sort,
            q.recency,
            q.from_date,
            q.to_date,
            q.language,
            q.include_content,
            q.expansions,
            weights.join(","),
        )
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

/// recency / from_date / to_date 필터. 날짜가 없는 문서는 필터로 떨구지 않는다(불확실 보존).
/// 기간을 서버에 넘기지 못하는 소스(RSS, OAI 등)의 결과도 여기서 걸러진다.
fn passes_date_filter(d: &Document, q: &SearchQuery, now: DateTime<Utc>) -> bool {
    let Some(published) = d.published_at else { return true };
    let (from, to) = q.effective_window(now);
    if from.is_some_and(|f| published < f) {
        return false;
    }
    // to 는 그날 끝까지 포함한다(날짜만 준 경우 00:00 이라 당일 문서가 빠지지 않게).
    if to.is_some_and(|t| published >= t + chrono::Duration::days(1)) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::FetchError;
    use crate::model::{DocIdentity, Recency, Score};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn doc(id: &str, kind: SourceKind, published: Option<DateTime<Utc>>) -> Document {
        Document {
            identity: DocIdentity { doi: None, arxiv_id: Some(id.to_string()), canonical_url: None, title_hash: 0 },
            source: kind,
            title: format!("unique title number {id} about topic {id}"),
            url: format!("http://x/{id}"),
            authors: Vec::new(),
            published_at: published,
            fetched_at: Utc::now(),
            summary: None,
            content: None,
            language: None,
            tags: Vec::new(),
            sources: vec![kind],
            score: Score::default(),
            extra: HashMap::new(),
        }
    }

    /// 호출 횟수를 세고, 지정한 결과나 에러를 돌려주는 소스.
    struct Fake {
        kind: SourceKind,
        calls: Arc<AtomicUsize>,
        fail: bool,
        docs: Vec<Document>,
    }

    #[async_trait::async_trait]
    impl Source for Fake {
        fn kind(&self) -> SourceKind {
            self.kind
        }
        async fn search(&self, _q: &SearchQuery) -> Result<Vec<Document>, FetchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(FetchError::RateLimit("429".to_string()))
            } else {
                Ok(self.docs.clone())
            }
        }
    }

    fn engine_with(fake: Fake) -> Engine {
        let mut e = Engine::new()
            .with_cache(Box::new(crate::cache::MemoryCache::new(Duration::from_secs(60), 10)));
        e.register(Box::new(fake));
        e
    }

    #[tokio::test]
    async fn caches_successful_reports_only() {
        let calls = Arc::new(AtomicUsize::new(0));
        let ok = engine_with(Fake {
            kind: SourceKind::Arxiv,
            calls: calls.clone(),
            fail: false,
            docs: vec![doc("1", SourceKind::Arxiv, None)],
        });
        let q = || SearchQuery::from_text("x", 5);
        assert_eq!(ok.search(q()).await.docs.len(), 1);
        assert_eq!(ok.search(q()).await.docs.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "second call is served from the cache");

        let calls = Arc::new(AtomicUsize::new(0));
        let bad = engine_with(Fake { kind: SourceKind::Arxiv, calls: calls.clone(), fail: true, docs: Vec::new() });
        let r = bad.search(q()).await;
        assert_eq!(r.warnings[0].kind, crate::error::WarningKind::RateLimited);
        bad.search(q()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a failed report is not cached");
    }

    #[tokio::test]
    async fn sort_order_is_part_of_the_cache_key() {
        let calls = Arc::new(AtomicUsize::new(0));
        let e = engine_with(Fake {
            kind: SourceKind::Arxiv,
            calls: calls.clone(),
            fail: false,
            docs: vec![doc("1", SourceKind::Arxiv, None)],
        });
        e.search(SearchQuery::from_text("x", 5)).await;
        e.search(SearchQuery::from_text("x", 5).with_sort(crate::model::SortOrder::Relevance)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn surfaces_unconfigured_sources_notes_and_bad_ranges() {
        use chrono::TimeZone;
        let mut e = Engine::new();
        e.note_unconfigured(SourceKind::Youtube, "youtube needs youtube_api_key");
        e.register(Box::new(Fake {
            kind: SourceKind::Arxiv,
            calls: Arc::new(AtomicUsize::new(0)),
            fail: false,
            docs: vec![doc("1", SourceKind::Arxiv, None)],
        }));
        let mut q = SearchQuery::from_text("x", 5);
        q.expansions = vec!["y".to_string()];
        let r = e.search(q).await;
        assert_eq!(r.docs.len(), 1);
        assert!(r.warnings.iter().any(|w| w.kind == WarningKind::Unconfigured && w.source == SourceKind::Youtube));
        assert!(r.warnings.iter().any(|w| w.kind == WarningKind::Notice && w.message.contains("expansions")));
        assert!(!r.warnings.iter().any(ConnectorWarning::is_failure));

        let from = Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap();
        let to = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let bad = e.search(SearchQuery::from_text("x", 5).with_dates(Some(from), Some(to))).await;
        assert!(bad.docs.is_empty() && bad.warnings[0].message.contains("invalid date range"));
    }

    /// 느린 소스가 먼저 등록돼 있어도 결과는 등록 순서 기준으로 같아야 한다.
    struct Slow {
        kind: SourceKind,
        delay_ms: u64,
        doc: Document,
    }

    #[async_trait::async_trait]
    impl Source for Slow {
        fn kind(&self) -> SourceKind {
            self.kind
        }
        async fn search(&self, _q: &SearchQuery) -> Result<Vec<Document>, FetchError> {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            Ok(vec![self.doc.clone()])
        }
    }

    #[tokio::test]
    async fn completion_order_does_not_change_the_representative() {
        // 같은 논문을 두 소스가 돌려준다. 어느 쪽이 먼저 끝나든 먼저 등록된 소스의 문서가 대표다.
        let run = |first_delay: u64, second_delay: u64| async move {
            let mut e = Engine::new();
            e.register(Box::new(Slow { kind: SourceKind::Arxiv, delay_ms: first_delay, doc: doc("1", SourceKind::Arxiv, None) }));
            e.register(Box::new(Slow { kind: SourceKind::Scholar, delay_ms: second_delay, doc: doc("1", SourceKind::Scholar, None) }));
            e.search(SearchQuery::from_text("x", 5)).await
        };
        let a = run(60, 0).await;
        let b = run(0, 60).await;
        assert_eq!(a.docs.len(), 1);
        assert_eq!(a.docs[0].source, SourceKind::Arxiv);
        assert_eq!(b.docs[0].source, SourceKind::Arxiv);
        assert_eq!(a.docs[0].sources, b.docs[0].sources);
    }

    #[tokio::test]
    async fn timeout_covers_waiting_for_the_source() {
        let mut e = Engine::new().with_timeout(Duration::from_millis(50));
        e.register(Box::new(Slow { kind: SourceKind::News, delay_ms: 400, doc: doc("1", SourceKind::News, None) }));
        let r = e.search(SearchQuery::from_text("x", 5)).await;
        assert!(r.docs.is_empty());
        assert_eq!(r.warnings[0].kind, WarningKind::Timeout);
    }

    #[test]
    fn date_filter_uses_recency_and_inclusive_end() {
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 11, 29, 12, 0, 0).unwrap();
        let d = |y, m, day, h| doc("1", SourceKind::News, Some(Utc.with_ymd_and_hms(y, m, day, h, 0, 0).unwrap()));
        let week = SearchQuery::from_text("x", 5).with_recency(Recency::Week);
        assert!(passes_date_filter(&d(2026, 11, 25, 0), &week, now));
        assert!(!passes_date_filter(&d(2026, 11, 1, 0), &week, now));

        let to = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let ranged = SearchQuery::from_text("x", 5).with_dates(None, Some(to));
        assert!(passes_date_filter(&d(2026, 11, 20, 15), &ranged, now), "the end day is included");
        assert!(!passes_date_filter(&d(2026, 11, 21, 0), &ranged, now));
        assert!(passes_date_filter(&doc("2", SourceKind::News, None), &ranged, now), "undated docs are kept");
    }
}
