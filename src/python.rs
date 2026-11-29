//! PyO3 바인딩 — `feature = "python"` 활성 시 cdylib 으로 빌드되어 `import rust_scholar_transformer`
//! 로 사용한다. abi3(Python 3.9+) 단일 휠. 동기 우선(sync-first): 내부 tokio 런타임에서 block_on
//! 으로 완료시켜 일반 함수처럼 노출한다(asyncio/Jupyter 환경 차이 회피). 결과는 JSON 문자열.
//! 검색 중에는 GIL 을 놓으므로 여러 파이썬 스레드가 리트리버 하나를 함께 쓸 수 있다.
//!
//! ```python
//! from rust_scholar_transformer import Retriever
//! r = Retriever(sources=["arxiv", "s2"], cache="memory")
//! docs = r.search('"speaker diarization"', limit=20, sort="citations", recency="year")  # JSON 문자열
//! ```

use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyModule;

use crate::cache::MemoryCache;
use crate::model::{Recency, SortOrder, SourceKind};
use crate::sources::{
    ArxivOaiSource, ArxivSource, BraveProvider, FeedSource, GoogleNewsSource, RssSource,
    SemanticScholarSource, WebSource, YoutubeSource,
};
use crate::{Engine, SearchQuery};

/// `search(limit=...)` 의 상한. 소스 한 번의 호출이 돌려줄 수 있는 양을 넘는 값은 뜻이 없다.
const MAX_LIMIT: usize = 1000;

#[pyclass(frozen)]
struct Retriever {
    engine: Engine,
    rt: tokio::runtime::Runtime,
}

/// `"YYYY-MM-DD"` 또는 RFC 3339 시각을 UTC 로 읽는다.
fn parse_date(name: &str, s: &str) -> PyResult<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        if let Some(dt) = d.and_hms_opt(0, 0, 0) {
            return Ok(Utc.from_utc_datetime(&dt));
        }
    }
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| PyValueError::new_err(format!("{name} must be 'YYYY-MM-DD' or RFC 3339, got '{s}'")))
}

fn parse_kind(s: &str) -> Option<SourceKind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "arxiv" | "arxiv_oai" => Some(SourceKind::Arxiv),
        "news" => Some(SourceKind::News),
        "blog" => Some(SourceKind::Blog),
        "youtube" => Some(SourceKind::Youtube),
        "web" => Some(SourceKind::Web),
        "s2" | "scholar" | "semantic_scholar" => Some(SourceKind::Scholar),
        _ => None,
    }
}

#[pymethods]
impl Retriever {
    /// 소스 목록과 자격증명으로 리트리버를 만든다.
    ///
    /// sources: `"arxiv"` | `"arxiv_oai"` | `"s2"` | `"news"` | `"blog"` | `"youtube"` | `"web"`
    /// (기본 `["arxiv","news"]`). 모르는 이름은 `ValueError` 다.
    ///
    /// - `arxiv_categories`: arXiv 라이브 API 의 분류 한정(예: `["cs.CL", "eess.AS"]`).
    /// - `arxiv_oai_set`, `arxiv_oai_days`, `arxiv_oai_max_pages`: OAI 경로(최근 구간 전량 수확) 설정.
    /// - `timeout_secs`: 소스별 타임아웃(기본 10초). 재시도 대기 예산은 이 값의 70% 로 맞춘다.
    /// - `s2_api_key`, `s2_fields_of_study`, `s2_min_citations`: Semantic Scholar(`"s2"`) 설정.
    ///   키 없이 동작하지만 공유 한도라 429 가 잦다.
    /// - `user_agent`: 모든 소스의 User-Agent(연락처를 넣을 때). 기본값은 패키지 버전을 담는다.
    /// - `news_locale`: 뉴스 로케일 태그(예: `"ko-KR"`). 기본 `en-US`.
    /// - `cache`: `"memory"` | `"disk"` | `None`(기본). `cache_ttl_secs`(기본 3600),
    ///   `cache_path`(디스크 캐시 파일, `"disk"` 일 때 필수). 소스가 실패한 결과는 캐시하지 않는다.
    /// - `source_weights`: 순위 융합의 소스별 가중치(예: `{"arxiv": 1.0, "news": 0.5}`). 기본 1.0.
    #[new]
    #[pyo3(signature = (
        sources=None,
        rss_feeds=None,
        youtube_api_key=None,
        brave_api_key=None,
        arxiv_categories=None,
        arxiv_oai_set=None,
        arxiv_oai_days=None,
        arxiv_oai_max_pages=None,
        timeout_secs=None,
        s2_api_key=None,
        s2_fields_of_study=None,
        s2_min_citations=None,
        user_agent=None,
        news_locale=None,
        cache=None,
        cache_ttl_secs=None,
        cache_path=None,
        source_weights=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        sources: Option<Vec<String>>,
        rss_feeds: Option<Vec<String>>,
        youtube_api_key: Option<String>,
        brave_api_key: Option<String>,
        arxiv_categories: Option<Vec<String>>,
        arxiv_oai_set: Option<String>,
        arxiv_oai_days: Option<i64>,
        arxiv_oai_max_pages: Option<usize>,
        timeout_secs: Option<u64>,
        s2_api_key: Option<String>,
        s2_fields_of_study: Option<Vec<String>>,
        s2_min_citations: Option<u32>,
        user_agent: Option<String>,
        news_locale: Option<String>,
        cache: Option<String>,
        cache_ttl_secs: Option<u64>,
        cache_path: Option<String>,
        source_weights: Option<std::collections::HashMap<String, f64>>,
    ) -> PyResult<Self> {
        let rt = tokio::runtime::Runtime::new().map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let mut engine = Engine::new();
        if let Some(secs) = timeout_secs {
            engine = engine.with_timeout(Duration::from_secs(secs.max(1)));
        }
        // 재시도 대기는 타임아웃 안에서 끝나야 한다. 넘으면 소스가 통째로 타임아웃 경고가 된다.
        let retry_budget = engine.timeout().mul_f64(0.7);

        if let Some(weights) = &source_weights {
            for (name, w) in weights {
                let kind = parse_kind(name)
                    .ok_or_else(|| PyValueError::new_err(format!("unknown source in source_weights: '{name}'")))?;
                engine = engine.with_source_weight(kind, *w);
            }
        }

        let ttl = Duration::from_secs(cache_ttl_secs.unwrap_or(3600).max(1));
        match cache.as_deref().map(str::trim) {
            None | Some("") | Some("none") => {}
            Some("memory") => engine = engine.with_cache(Box::new(MemoryCache::new(ttl, 1024))),
            Some("disk") => {
                #[cfg(feature = "cache-disk")]
                {
                    let path = cache_path
                        .as_deref()
                        .ok_or_else(|| PyValueError::new_err("cache='disk' needs cache_path"))?;
                    let disk = crate::cache::DiskCache::open(path, ttl)
                        .map_err(|e| PyRuntimeError::new_err(format!("open disk cache {path}: {e}")))?;
                    engine = engine.with_cache(Box::new(disk));
                }
                #[cfg(not(feature = "cache-disk"))]
                {
                    let _ = &cache_path;
                    return Err(PyValueError::new_err("this build has no disk cache (cache-disk feature)"));
                }
            }
            Some(other) => {
                return Err(PyValueError::new_err(format!("cache must be 'memory', 'disk' or None, got '{other}'")))
            }
        }

        let wanted = sources.unwrap_or_else(|| vec!["arxiv".to_string(), "news".to_string()]);
        for s in &wanted {
            match s.as_str() {
                "arxiv" => {
                    let mut src = ArxivSource::new().with_retry_budget(retry_budget);
                    if let Some(cats) = &arxiv_categories {
                        src = src.with_categories(cats.clone());
                    }
                    if let Some(ua) = &user_agent {
                        src = src.with_user_agent(ua.clone());
                    }
                    engine.register(Box::new(src));
                }
                "arxiv_oai" => {
                    let mut src = ArxivOaiSource::new();
                    if let Some(set) = &arxiv_oai_set {
                        src = src.with_set(set.clone());
                    }
                    if let Some(days) = arxiv_oai_days {
                        src = src.with_from_days(days);
                    }
                    if let Some(pages) = arxiv_oai_max_pages {
                        src = src.with_max_pages(pages);
                    }
                    engine.register(Box::new(src));
                }
                "s2" | "scholar" | "semantic_scholar" => {
                    let mut src = SemanticScholarSource::new();
                    src = src.with_retry_policy(crate::sources::RetryPolicy::new(
                        3,
                        Duration::from_secs(2),
                        retry_budget,
                    ));
                    if let Some(k) = &s2_api_key {
                        src = src.with_api_key(k.clone());
                    }
                    if let Some(f) = &s2_fields_of_study {
                        src = src.with_fields_of_study(f.clone());
                    }
                    if let Some(n) = s2_min_citations {
                        src = src.with_min_citations(n);
                    }
                    if let Some(ua) = &user_agent {
                        src = src.with_user_agent(ua.clone());
                    }
                    engine.register(Box::new(src));
                }
                "news" => {
                    let mut src = GoogleNewsSource::new();
                    if let Some(tag) = &news_locale {
                        src = src.with_locale_tag(tag);
                    }
                    if let Some(ua) = &user_agent {
                        src = src.with_user_agent(ua.clone());
                    }
                    engine.register(Box::new(src));
                }
                // 설정이 없어 돌릴 수 없는 소스는 조용히 빼지 않고 검색마다 경고로 알린다.
                "blog" => match rss_feeds.as_ref().filter(|f| !f.is_empty()) {
                    Some(feeds) => {
                        let fs = feeds
                            .iter()
                            .enumerate()
                            .map(|(i, u)| FeedSource::new(format!("feed{}", i + 1), u.clone()))
                            .collect();
                        engine.register(Box::new(RssSource::new(fs)));
                    }
                    None => {
                        engine.note_unconfigured(SourceKind::Blog, "source 'blog' needs rss_feeds; it was not searched");
                    }
                },
                "youtube" => match youtube_api_key.as_ref().filter(|k| !k.trim().is_empty()) {
                    Some(k) => {
                        engine.register(Box::new(YoutubeSource::new(k.clone())));
                    }
                    None => {
                        engine.note_unconfigured(
                            SourceKind::Youtube,
                            "source 'youtube' needs youtube_api_key; it was not searched",
                        );
                    }
                },
                "web" => match brave_api_key.as_ref().filter(|k| !k.trim().is_empty()) {
                    Some(k) => {
                        engine.register(Box::new(WebSource::new(Box::new(BraveProvider::new(k.clone())))));
                    }
                    None => {
                        engine.note_unconfigured(SourceKind::Web, "source 'web' needs brave_api_key; it was not searched");
                    }
                },
                other => {
                    return Err(PyValueError::new_err(format!(
                        "unknown source '{other}' (use arxiv, arxiv_oai, s2, news, blog, youtube, web)"
                    )))
                }
            }
        }
        Ok(Self { engine, rt })
    }

    /// 질의를 실행하고 결과를 JSON 문자열로 돌려준다(동기). 내부에서 동시 fan-out + 융합 + 중복제거.
    ///
    /// - `sort`: `"recent"`(기본) | `"relevance"` | `"citations"`. 인용순은 `"s2"` 만 지원하고
    ///   arXiv 는 적합도순으로 대신한다.
    /// - `from_date`, `to_date`: `"YYYY-MM-DD"` 또는 RFC 3339. 양끝 포함, 한쪽만 줘도 된다.
    /// - `recency`: `"day"` | `"week"` | `"month"` | `"year"`. 오늘부터 거꾸로 센 창.
    ///
    /// 기간은 arXiv, Semantic Scholar, 뉴스에는 서버 질의로 넘어가고, 그 밖의 소스는 받은 뒤
    /// 게재일로 거른다. 게재일이 없는 문서는 거르지 않는다.
    #[pyo3(signature = (query, limit=20, sort=None, from_date=None, to_date=None, recency=None))]
    #[allow(clippy::too_many_arguments)]
    fn search(
        &self,
        py: Python<'_>,
        query: &str,
        limit: usize,
        sort: Option<&str>,
        from_date: Option<&str>,
        to_date: Option<&str>,
        recency: Option<&str>,
    ) -> PyResult<String> {
        let mut q = SearchQuery::from_text(query, limit);
        if let Some(s) = sort {
            q.sort = SortOrder::parse(s).ok_or_else(|| {
                PyValueError::new_err(format!("sort must be 'recent', 'relevance' or 'citations', got '{s}'"))
            })?;
        }
        if let Some(r) = recency {
            q.recency = Some(Recency::parse(r).ok_or_else(|| {
                PyValueError::new_err(format!("recency must be 'day', 'week', 'month' or 'year', got '{r}'"))
            })?);
        }
        q.from_date = from_date.map(|d| parse_date("from_date", d)).transpose()?;
        q.to_date = to_date.map(|d| parse_date("to_date", d)).transpose()?;
        if limit == 0 || limit > MAX_LIMIT {
            return Err(PyValueError::new_err(format!("limit must be between 1 and {MAX_LIMIT}, got {limit}")));
        }
        if let (Some(f), Some(t)) = (q.from_date, q.to_date) {
            if f > t {
                return Err(PyValueError::new_err("from_date is after to_date"));
            }
        }

        let report = py.allow_threads(|| self.rt.block_on(self.engine.search(q)));
        serde_json::to_string(&report).map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
}

#[pymodule]
fn rust_scholar_transformer(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_class::<Retriever>()?;
    Ok(())
}
