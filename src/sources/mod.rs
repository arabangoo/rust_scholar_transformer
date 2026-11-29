//! 소스 어댑터들. 각 어댑터는 [`crate::source::Source`] 를 구현한다.
//!
//! - arXiv: [`ArxivSource`](arxiv::ArxivSource) (라이브 검색 API, 1순위 — 전체 아카이브 검색) ·
//!   [`ArxivOaiSource`](arxiv_oai::ArxivOaiSource) (OAI-PMH, 보조 — 최근 구간 전량 수확·폴백)
//! - Semantic Scholar 학술 그래프: [`SemanticScholarSource`](semantic_scholar::SemanticScholarSource)
//!   (인용 수, 분야, 기간 필터. 무키 동작, 키가 있으면 전용 한도)
//! - 블로그/RSS 구독: [`RssSource`](rss::RssSource)
//! - Google News 검색: [`GoogleNewsSource`](news::GoogleNewsSource)
//! - 유튜브 메타데이터: [`YoutubeSource`](youtube::YoutubeSource)
//! - 웹 검색(provider 추상화): [`WebSource`](web::WebSource) + [`BraveProvider`](web::BraveProvider)

pub mod arxiv;
pub mod arxiv_oai;
pub(crate) mod feed_common;
pub mod http_retry;
pub mod news;
pub mod rss;
pub mod semantic_scholar;
pub mod web;
pub mod youtube;

pub use arxiv::ArxivSource;
pub use arxiv_oai::ArxivOaiSource;
pub use news::GoogleNewsSource;
pub use http_retry::{default_user_agent, RetryPolicy};
pub use rss::{FeedSource, RssSource};
pub use semantic_scholar::SemanticScholarSource;
pub use web::{BraveProvider, WebProvider, WebSource};
pub use youtube::YoutubeSource;
