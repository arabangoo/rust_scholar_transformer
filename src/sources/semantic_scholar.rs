//! Semantic Scholar 어댑터 — 학술 그래프 API(`api.semanticscholar.org/graph/v1`).
//!
//! arXiv API 에 없는 두 가지를 채운다. **인용 수**(영향력 있는 논문을 고르는 신호)와 **기간 필터가
//! 걸린 인용순·최신순 정렬**이다. arXiv 는 제출일 최신순으로만 넉넉히 받을 수 있어, 붐비는 분류는
//! 100편이 하루이틀 치다. "최근 한 달 중 반응이 큰 논문"이나 "이 분야의 고전"은 이 소스로 받는다.
//!
//! 엔드포인트는 정렬에 따라 갈린다.
//! - 최신순, 인용순: 대량 검색 `/paper/search/bulk`(`sort=publicationDate:desc|citationCount:desc`,
//!   호출당 최대 1,000편). 적합도 순위는 없다.
//! - 적합도순: `/paper/search`(적합도 순위, 호출당 최대 100편).
//!
//! 키 없이 동작한다. 다만 비인증 호출은 전체 사용자가 한도를 나눠 써서 429 가 잦다. 서비스에서는
//! 무료 키를 받아 [`SemanticScholarSource::with_api_key`] 로 넘긴다(`x-api-key` 헤더).
//!
//! 문서 정체성은 `externalIds` 의 DOI 와 arXiv ID 로 채운다. 그래서 같은 논문을 arXiv 소스도
//! 돌려줬으면 융합 단계에서 하나로 합쳐지고, 인용 수는 `extra` 로 넘어간다.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::Deserialize;

use crate::error::FetchError;
use crate::model::{Author, DocIdentity, Document, Score, SearchQuery, SortOrder, SourceKind};
use crate::normalize::{canonicalize_url, normalize_title, title_hash};
use crate::source::{RatePolicy, Source, SourceNote, SourceOutput};

use super::http_retry::{default_user_agent, read_text_capped, send_with_retry, RetryPolicy, DEFAULT_BODY_LIMIT};

const DEFAULT_BASE_URL: &str = "https://api.semanticscholar.org/graph/v1";
const FIELDS: &str = "title,abstract,year,publicationDate,citationCount,influentialCitationCount,externalIds,authors,venue,url,openAccessPdf,fieldsOfStudy";
/// 적합도 검색의 호출당 상한.
const RELEVANCE_MAX: usize = 100;
/// 대량 검색의 호출당 상한.
const BULK_MAX: usize = 1000;

/// Semantic Scholar 논문 검색 어댑터.
pub struct SemanticScholarSource {
    client: reqwest::Client,
    base_url: String,
    user_agent: String,
    api_key: Option<String>,
    fields_of_study: Vec<String>,
    min_citations: Option<u32>,
    retry: RetryPolicy,
}

impl SemanticScholarSource {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: DEFAULT_BASE_URL.to_string(),
            user_agent: default_user_agent(),
            api_key: None,
            fields_of_study: Vec::new(),
            min_citations: None,
            // 2초, 4초까지 기다리고(합 6초) 그 뒤는 RateLimit 으로 돌려준다. 엔진 기본 타임아웃 10초 안.
            retry: RetryPolicy::new(3, Duration::from_secs(2), Duration::from_secs(6)),
        }
    }

    /// API 키(`x-api-key`). 없으면 공유 한도로 동작한다.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        let k = key.into();
        self.api_key = if k.trim().is_empty() { None } else { Some(k) };
        self
    }

    /// 분야 한정(예: `["Computer Science", "Engineering"]`). Semantic Scholar 의 분야 이름을 쓴다.
    pub fn with_fields_of_study(mut self, fields: Vec<String>) -> Self {
        self.fields_of_study = fields.into_iter().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect();
        self
    }

    /// 인용 수 하한. 고전이나 영향력 있는 논문만 받을 때 쓴다.
    pub fn with_min_citations(mut self, n: u32) -> Self {
        self.min_citations = Some(n);
        self
    }

    /// 베이스 URL 교체(테스트의 모킹 서버 등).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    /// User-Agent 교체(연락처를 넣을 때).
    pub fn with_user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    /// 재시도 정책 교체.
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// (논문들, 서버에 더 남았는가). 한 번의 호출만 한다(쪽 넘김 없음).
    async fn fetch(&self, q: &SearchQuery) -> Result<(Vec<S2Paper>, bool), FetchError> {
        let relevance = q.sort == SortOrder::Relevance;
        let url = if relevance {
            format!("{}/paper/search", self.base_url)
        } else {
            format!("{}/paper/search/bulk", self.base_url)
        };

        let mut params: Vec<(&str, String)> =
            vec![("query", q.text.trim().to_string()), ("fields", FIELDS.to_string())];
        if relevance {
            params.push(("limit", q.limit.clamp(1, RELEVANCE_MAX).to_string()));
        } else {
            let sort = match q.sort {
                SortOrder::Citations => "citationCount:desc",
                _ => "publicationDate:desc",
            };
            params.push(("sort", sort.to_string()));
        }
        let (from, to) = q.effective_window(Utc::now());
        if from.is_some() || to.is_some() {
            let f = from.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
            let t = to.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
            params.push(("publicationDateOrYear", format!("{f}:{t}")));
        }
        if !self.fields_of_study.is_empty() {
            params.push(("fieldsOfStudy", self.fields_of_study.join(",")));
        }
        if let Some(n) = self.min_citations {
            params.push(("minCitationCount", n.to_string()));
        }

        let resp = send_with_retry("Semantic Scholar", self.retry, || {
            let mut req = self
                .client
                .get(&url)
                .header(reqwest::header::USER_AGENT, self.user_agent.as_str())
                .header(reqwest::header::ACCEPT, "application/json")
                .query(&params);
            if let Some(k) = &self.api_key {
                req = req.header("x-api-key", k.as_str());
            }
            req
        })
        .await?;

        let body = read_text_capped(resp, "Semantic Scholar", DEFAULT_BODY_LIMIT).await?;
        let parsed: S2Response = serde_json::from_str(&body).map_err(|e| FetchError::Parse(e.to_string()))?;
        let cap = if relevance { RELEVANCE_MAX } else { BULK_MAX };
        // 요청 개수가 한 호출의 상한을 넘고 서버에 더 남아 있으면 덜 받은 것이다.
        let server_has_more = parsed.token.is_some() || parsed.next.is_some();
        let truncated = q.limit > cap && server_has_more;
        Ok((parsed.data.into_iter().take(q.limit.clamp(1, cap)).collect(), truncated))
    }
}

impl Default for SemanticScholarSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Source for SemanticScholarSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Scholar
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Document>, FetchError> {
        Ok(self.search_with_notes(query).await?.docs)
    }

    async fn search_with_notes(&self, query: &SearchQuery) -> Result<SourceOutput, FetchError> {
        if query.text.trim().is_empty() {
            return Err(FetchError::InvalidQuery("empty query text".to_string()));
        }
        let now = Utc::now();
        let (papers, truncated) = self.fetch(query).await?;
        let mut notes = Vec::new();
        if truncated {
            notes.push(SourceNote::notice(format!(
                "Semantic Scholar returned one page ({} papers); limit {} needs pagination, which is not implemented",
                papers.len(),
                query.limit
            )));
        }
        Ok(SourceOutput { docs: papers.into_iter().filter_map(|p| paper_to_doc(p, now)).collect(), notes })
    }

    fn rate_policy(&self) -> RatePolicy {
        // 키가 있으면 초당 1건이 공식 기본 한도다. 키가 없으면 공유 한도라 같은 간격을 지킨다.
        RatePolicy { min_interval_ms: 1000, max_concurrency: 1, daily_quota: None }
    }
}

// ── 응답 구조체 ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct S2Response {
    #[serde(default)]
    data: Vec<S2Paper>,
    /// 대량 검색의 다음 쪽 토큰(더 없으면 null).
    #[serde(default)]
    token: Option<String>,
    /// 적합도 검색의 다음 offset(더 없으면 없음).
    #[serde(default)]
    next: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct S2Paper {
    #[serde(default)]
    paper_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default, rename = "abstract")]
    abstract_text: Option<String>,
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    publication_date: Option<String>,
    #[serde(default)]
    citation_count: Option<u64>,
    #[serde(default)]
    influential_citation_count: Option<u64>,
    #[serde(default)]
    external_ids: Option<HashMap<String, serde_json::Value>>,
    #[serde(default)]
    authors: Vec<S2Author>,
    #[serde(default)]
    venue: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    open_access_pdf: Option<S2Pdf>,
    #[serde(default)]
    fields_of_study: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct S2Author {
    #[serde(default)]
    author_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct S2Pdf {
    #[serde(default)]
    url: Option<String>,
}

// ── 정규화 ───────────────────────────────────────────────────────────

fn ext_id(ids: &Option<HashMap<String, serde_json::Value>>, key: &str) -> Option<String> {
    let v = ids.as_ref()?.get(key)?;
    let s = match v {
        serde_json::Value::String(s) => s.trim().to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn paper_to_doc(p: S2Paper, now: DateTime<Utc>) -> Option<Document> {
    let title = normalize_title(p.title.as_deref().unwrap_or(""));
    if title.is_empty() {
        return None;
    }
    let arxiv_id = ext_id(&p.external_ids, "ArXiv");
    let doi = ext_id(&p.external_ids, "DOI");
    // 읽는 사람이 바로 여는 주소: arXiv 논문이면 arXiv 초록 페이지, 아니면 Semantic Scholar 페이지.
    let url = match &arxiv_id {
        Some(id) => format!("https://arxiv.org/abs/{id}"),
        None => p
            .url
            .clone()
            .or_else(|| p.paper_id.as_ref().map(|id| format!("https://www.semanticscholar.org/paper/{id}")))
            .unwrap_or_default(),
    };
    let published_at = p
        .publication_date
        .as_deref()
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| Utc.from_utc_datetime(&dt));

    let mut extra: HashMap<String, serde_json::Value> = HashMap::new();
    if let Some(n) = p.citation_count {
        extra.insert("citationCount".to_string(), n.into());
    }
    if let Some(n) = p.influential_citation_count {
        extra.insert("influentialCitationCount".to_string(), n.into());
    }
    if let Some(y) = p.year {
        extra.insert("year".to_string(), y.into());
    }
    if let Some(v) = p.venue.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        extra.insert("venue".to_string(), v.into());
    }
    if let Some(id) = &p.paper_id {
        extra.insert("s2PaperId".to_string(), id.clone().into());
    }
    if let Some(pdf) = p.open_access_pdf.and_then(|o| o.url).filter(|u| !u.trim().is_empty()) {
        extra.insert("openAccessPdf".to_string(), pdf.into());
    }

    let authors = p
        .authors
        .into_iter()
        .filter_map(|a| {
            let name = normalize_title(a.name.as_deref().unwrap_or(""));
            if name.is_empty() {
                None
            } else {
                Some(Author { name, id: a.author_id })
            }
        })
        .collect();

    Some(Document {
        identity: DocIdentity {
            doi,
            arxiv_id,
            canonical_url: canonicalize_url(&url),
            title_hash: title_hash(&title),
        },
        source: SourceKind::Scholar,
        title,
        url,
        authors,
        published_at,
        fetched_at: now,
        summary: p.abstract_text.map(|s| normalize_title(&s)).filter(|s| !s.is_empty()),
        content: None,
        language: None,
        tags: p.fields_of_study.unwrap_or_default(),
        sources: vec![SourceKind::Scholar],
        score: Score::default(),
        extra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_paper_to_document_with_citations_and_identity() {
        let json = r#"{"total":1,"token":null,"data":[{
            "paperId":"abc","title":"NOTSOFAR-1 Challenge","abstract":"A  dataset.","year":2024,
            "publicationDate":"2024-01-16","citationCount":90,"influentialCitationCount":12,
            "externalIds":{"ArXiv":"2401.08887","DOI":"10.48550/arXiv.2401.08887","CorpusId":267028536},
            "authors":[{"authorId":"1","name":"A. Vinnikov"}],"venue":"Interspeech",
            "url":"https://www.semanticscholar.org/paper/abc","openAccessPdf":{"url":"https://arxiv.org/pdf/2401.08887"},
            "fieldsOfStudy":["Computer Science"]}]}"#;
        let parsed: S2Response = serde_json::from_str(json).unwrap();
        let doc = paper_to_doc(parsed.data.into_iter().next().unwrap(), Utc::now()).unwrap();
        assert_eq!(doc.source, SourceKind::Scholar);
        assert_eq!(doc.url, "https://arxiv.org/abs/2401.08887");
        assert_eq!(doc.identity.arxiv_id.as_deref(), Some("2401.08887"));
        assert_eq!(doc.identity.doi.as_deref(), Some("10.48550/arXiv.2401.08887"));
        assert_eq!(doc.extra.get("citationCount"), Some(&serde_json::json!(90)));
        assert_eq!(doc.extra.get("venue"), Some(&serde_json::json!("Interspeech")));
        assert_eq!(doc.published_at.unwrap().format("%Y-%m-%d").to_string(), "2024-01-16");
        assert_eq!(doc.summary.as_deref(), Some("A dataset."));
        assert_eq!(doc.tags, vec!["Computer Science".to_string()]);
    }

    #[test]
    fn tolerates_missing_fields_and_skips_untitled() {
        let json = r#"{"data":[{"paperId":"p1","title":null},{"paperId":"p2","title":"Only Title"}]}"#;
        let parsed: S2Response = serde_json::from_str(json).unwrap();
        let docs: Vec<Document> =
            parsed.data.into_iter().filter_map(|p| paper_to_doc(p, Utc::now())).collect();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].url, "https://www.semanticscholar.org/paper/p2");
        assert!(docs[0].published_at.is_none());
    }
}
