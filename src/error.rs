//! 타입드 에러와 검색 결과 보고. 공개 라이브러리 API 는 anyhow 가 아니라 타입드 에러를
//! 노출해 호출자가 실패 종류로 분기할 수 있게 한다.

use crate::model::{Document, SourceKind};
use serde::{Deserialize, Serialize};

/// 소스 어댑터·수집 단계에서 발생하는 에러.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("http request failed: {0}")]
    Http(String),
    #[error("parse failed: {0}")]
    Parse(String),
    #[error("rate limit exceeded: {0}")]
    RateLimit(String),
    #[error("invalid query: {0}")]
    InvalidQuery(String),
}

/// 경고의 종류. 메시지 문자열을 해석하지 않고 분기할 수 있게 한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WarningKind {
    /// 정상 응답, 0건.
    Empty,
    /// 소스별 타임아웃 초과.
    Timeout,
    /// 한도 초과(HTTP 429)로 재시도 예산을 다 썼다.
    RateLimited,
    /// 소스 안의 일부만 실패했다(피드 여럿 중 하나 등). 받은 결과는 있다.
    Partial,
    /// 요청한 소스가 설정되지 않아 돌지 않았다(키나 피드 목록 없음).
    Unconfigured,
    /// 실패가 아닌 알림(지원하지 않는 정렬을 다른 것으로 대신함, 한 쪽만 받음 등).
    Notice,
    /// 그 밖의 실패(네트워크, 파싱, 잘못된 질의).
    #[default]
    Error,
}

/// 한 소스의 부분 실패. 전체 검색을 실패시키지 않고 결과와 함께 보고된다.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorWarning {
    pub source: SourceKind,
    pub message: String,
    /// 경고 종류(0.3.0 추가). 옛 JSON 에 없으면 `error` 로 읽는다.
    #[serde(default)]
    pub kind: WarningKind,
}

impl ConnectorWarning {
    pub fn new(source: SourceKind, message: impl Into<String>) -> Self {
        Self { source, message: message.into(), kind: WarningKind::Error }
    }

    /// 수집 에러를 종류와 함께 경고로 바꾼다.
    pub fn from_error(source: SourceKind, e: &FetchError) -> Self {
        let kind = match e {
            FetchError::RateLimit(_) => WarningKind::RateLimited,
            _ => WarningKind::Error,
        };
        Self { source, message: e.to_string(), kind }
    }

    pub fn timeout(source: SourceKind) -> Self {
        Self { source, message: "source timed out".to_string(), kind: WarningKind::Timeout }
    }

    /// 종류를 지정해 만든다.
    pub fn with_kind(source: SourceKind, kind: WarningKind, message: impl Into<String>) -> Self {
        Self { source, message: message.into(), kind }
    }

    /// 다시 시도하면 달라질 수 있는 실패인가. 0건, 미설정, 알림은 실패가 아니다.
    /// 엔진은 이런 실패가 하나라도 있는 결과를 캐시하지 않는다.
    pub fn is_failure(&self) -> bool {
        matches!(
            self.kind,
            WarningKind::Timeout | WarningKind::RateLimited | WarningKind::Error | WarningKind::Partial
        )
    }

    /// 소스가 정상 응답했지만 결과가 0건인 경우. 실패가 아니라 정보지만 경고로 올린다 —
    /// 이게 없으면 호출자가 "이 소스에 없었다"와 "이 소스가 안 돌았다"를 구분할 수 없다.
    pub fn empty(source: SourceKind) -> Self {
        Self { source, message: "source returned 0 documents".to_string(), kind: WarningKind::Empty }
    }
}

/// 검색 결과 + 부분 실패 경고. 부분 실패를 조용히 버리지 않는다.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchReport {
    pub docs: Vec<Document>,
    pub warnings: Vec<ConnectorWarning>,
}
