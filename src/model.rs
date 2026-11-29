//! 공통 데이터 모델 — 모든 소스가 수렴하는 단일 문서 타입과 질의 타입.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 출처 종류.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceKind {
    Arxiv,
    News,
    Blog,
    Youtube,
    Web,
    /// Semantic Scholar(학술 그래프: 인용 수, 분야, 게재 정보).
    Scholar,
}

/// 저자.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    pub name: String,
    pub id: Option<String>,
}

impl Author {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), id: None }
    }
}

/// 중복제거 기준이 되는 문서 정체성.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocIdentity {
    /// 학술 문서 최우선 식별자.
    pub doi: Option<String>,
    /// arXiv ID — 정규화 형태(`2301.00001v2` -> `2301.00001`).
    pub arxiv_id: Option<String>,
    /// 추적 파라미터를 제거한 정규 URL.
    pub canonical_url: Option<String>,
    /// 소문자화 + 특수문자 제거 후 해시. 정체성 식별자가 없을 때의 폴백.
    pub title_hash: u64,
}

/// 재랭킹 점수. 1차 정렬축은 `fused`(RRF), 나머지는 2차 신호.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Score {
    pub fused: f64,
    pub freshness: f64,
    pub authority: f64,
    pub relevance: f64,
}

/// 모든 소스가 수렴하는 단일 문서 타입.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    pub identity: DocIdentity,
    pub source: SourceKind,
    pub title: String,
    pub url: String,
    pub authors: Vec<Author>,
    pub published_at: Option<DateTime<Utc>>,
    pub fetched_at: DateTime<Utc>,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub language: Option<String>,
    pub tags: Vec<String>,
    /// 같은 문서를 제공한 소스들(병합 추적).
    pub sources: Vec<SourceKind>,
    pub score: Score,
    /// 소스별 원본 메타 보존.
    pub extra: HashMap<String, serde_json::Value>,
}

/// 신선도 윈도우.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Recency {
    Day,
    Week,
    Month,
    Year,
}

/// 결과 정렬 기준. 소스마다 지원 범위가 달라, 지원하지 않는 소스는 가장 가까운 정렬로 대신한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SortOrder {
    /// 최신순(기본). arXiv 제출일, Semantic Scholar 게재일.
    #[default]
    Recent,
    /// 질의 적합도순. arXiv `sortBy=relevance`, Semantic Scholar 적합도 검색.
    Relevance,
    /// 인용 수순. Semantic Scholar 만 지원하고 arXiv 는 적합도순으로 대신한다.
    Citations,
}

impl SortOrder {
    /// `"recent"`(`"submitted"`, `"date"`), `"relevance"`, `"citations"` 를 읽는다.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "recent" | "submitted" | "date" | "newest" => Some(Self::Recent),
            "relevance" | "relevant" => Some(Self::Relevance),
            "citations" | "citation" | "cited" => Some(Self::Citations),
            _ => None,
        }
    }
}

impl Recency {
    /// `"day"`, `"week"`, `"month"`, `"year"` 를 읽는다.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "day" | "1d" => Some(Self::Day),
            "week" | "7d" => Some(Self::Week),
            "month" | "30d" => Some(Self::Month),
            "year" | "1y" => Some(Self::Year),
            _ => None,
        }
    }

    /// 창의 길이(일).
    pub fn days(self) -> i64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 31,
            Self::Year => 366,
        }
    }
}

/// 출처 비의존 질의.
#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub text: String,
    /// 비어 있으면 등록된 모든 소스를 대상으로 한다.
    pub sources: Vec<SourceKind>,
    /// 통합 top-K(소스별 fetch 수가 아니라 최종 반환 개수).
    pub limit: usize,
    pub language: Option<String>,
    pub recency: Option<Recency>,
    pub from_date: Option<DateTime<Utc>>,
    pub to_date: Option<DateTime<Utc>>,
    /// 정렬 기준(기본 최신순).
    pub sort: SortOrder,
    /// 전문 추출 여부(비용·속도 영향). Phase 1 arXiv 에서는 미적용.
    pub include_content: bool,
    /// 호출자(LLM)가 제공하는 쿼리 확장. 코어는 받아 처리만 한다.
    pub expansions: Vec<String>,
}

impl SearchQuery {
    /// 텍스트 + 개수로 기본 질의를 만든다(나머지는 기본값).
    pub fn from_text(text: impl Into<String>, limit: usize) -> Self {
        Self {
            text: text.into(),
            sources: Vec::new(),
            limit,
            language: None,
            recency: None,
            from_date: None,
            to_date: None,
            sort: SortOrder::Recent,
            include_content: false,
            expansions: Vec::new(),
        }
    }

    /// 대상 소스를 한정한다.
    pub fn with_sources(mut self, sources: Vec<SourceKind>) -> Self {
        self.sources = sources;
        self
    }

    /// 정렬 기준을 정한다.
    pub fn with_sort(mut self, sort: SortOrder) -> Self {
        self.sort = sort;
        self
    }

    /// 신선도 창을 정한다(오늘부터 거꾸로).
    pub fn with_recency(mut self, recency: Recency) -> Self {
        self.recency = Some(recency);
        self
    }

    /// 게재일 범위를 정한다(양끝 포함, 한쪽만 줘도 된다).
    pub fn with_dates(mut self, from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>) -> Self {
        self.from_date = from;
        self.to_date = to;
        self
    }

    /// recency 와 from/to 를 합친 실제 기간. recency 는 `now` 기준 하한이 되고, 더 좁은 쪽이 이긴다.
    pub fn effective_window(&self, now: DateTime<Utc>) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        let rec_from = self.recency.map(|r| now - chrono::Duration::days(r.days()));
        let from = match (self.from_date, rec_from) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        (from, self.to_date)
    }
}
