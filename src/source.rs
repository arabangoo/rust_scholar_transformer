//! Source 트레이트 — 모든 출처의 공통 인터페이스. 새 소스는 이 트레이트만 구현하면
//! 엔진에 등록된다(코어 불변).

use crate::error::{FetchError, WarningKind};
use crate::model::{Document, SearchQuery, SourceKind};

/// 소스별 rate-limit 정책. 오케스트레이터가 RateLimiter 구성에 사용한다.
#[derive(Debug, Clone)]
pub struct RatePolicy {
    pub min_interval_ms: u64,
    pub max_concurrency: usize,
    pub daily_quota: Option<u32>,
}

impl Default for RatePolicy {
    fn default() -> Self {
        Self { min_interval_ms: 0, max_concurrency: 4, daily_quota: None }
    }
}

/// 소스가 결과와 함께 올리는 한 줄. 엔진이 [`crate::ConnectorWarning`] 으로 옮긴다.
#[derive(Debug, Clone)]
pub struct SourceNote {
    pub kind: WarningKind,
    pub message: String,
}

impl SourceNote {
    /// 실패가 아닌 알림.
    pub fn notice(message: impl Into<String>) -> Self {
        Self { kind: WarningKind::Notice, message: message.into() }
    }

    /// 소스 안의 부분 실패.
    pub fn partial(message: impl Into<String>) -> Self {
        Self { kind: WarningKind::Partial, message: message.into() }
    }
}

/// 문서와 노트.
#[derive(Debug, Clone, Default)]
pub struct SourceOutput {
    pub docs: Vec<Document>,
    pub notes: Vec<SourceNote>,
}

/// 모든 출처가 구현하는 공통 인터페이스.
#[async_trait::async_trait]
pub trait Source: Send + Sync {
    /// 소스 종류.
    fn kind(&self) -> SourceKind;

    /// 질의 -> 정규화된 문서. 네트워크·파싱 에러는 타입드 에러로.
    async fn search(&self, query: &SearchQuery) -> Result<Vec<Document>, FetchError>;

    /// 문서와 함께 노트(부분 실패, 대체 동작 알림)를 돌려준다. 엔진은 이 메서드를 부른다.
    /// 기본 구현은 [`Source::search`] 를 노트 없이 감싼다. 알릴 것이 있는 소스만 재정의한다.
    async fn search_with_notes(&self, query: &SearchQuery) -> Result<SourceOutput, FetchError> {
        Ok(SourceOutput { docs: self.search(query).await?, notes: Vec::new() })
    }

    /// 소스별 rate-limit 정책.
    fn rate_policy(&self) -> RatePolicy {
        RatePolicy::default()
    }
}
