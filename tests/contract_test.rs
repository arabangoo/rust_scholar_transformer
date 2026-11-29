//! 0.3.0 계약 회귀 테스트 — 부분 실패 표면화, 재시도 예산, 본문 상한, 기간과 정렬 질의,
//! Semantic Scholar 어댑터, 식별자 병합. 라이브 호출 대신 wiremock 으로 결정적으로 본다.

use std::time::{Duration, Instant};

use rust_scholar_transformer::{
    ArxivSource, Engine, FeedSource, FetchError, RssSource, SearchQuery, SemanticScholarSource,
    SortOrder, Source, SourceKind, WarningKind,
};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const RSS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>T</title>
  <item><title>Agentic AI breakthrough</title><link>https://blog.example.com/agentic</link>
    <pubDate>Wed, 01 Jan 2025 00:00:00 GMT</pubDate><description>agentic systems</description></item>
</channel></rss>"#;

const RSS_CASE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>T</title>
  <item><title>Agentic upper</title><link>https://example.org/ABC</link>
    <pubDate>Wed, 01 Jan 2025 00:00:00 GMT</pubDate><description>agentic one</description></item>
  <item><title>Agentic lower</title><link>https://example.org/abc</link>
    <pubDate>Wed, 01 Jan 2025 00:00:00 GMT</pubDate><description>agentic two</description></item>
  <item><title>Agentic upper</title><link>https://example.org/ABC</link>
    <pubDate>Wed, 01 Jan 2025 00:00:00 GMT</pubDate><description>agentic one</description></item>
</channel></rss>"#;

const ATOM: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry><id>http://arxiv.org/abs/2401.08887v1</id><title>NOTSOFAR-1 Challenge</title>
    <published>2024-01-16T00:00:00Z</published><summary>A dataset.</summary>
    <author><name>A</name></author></entry>
</feed>"#;

const S2: &str = r#"{"total":1,"token":null,"data":[{"paperId":"abc","title":"NOTSOFAR-1 Challenge",
  "abstract":"A dataset.","year":2024,"publicationDate":"2024-01-16","citationCount":90,
  "influentialCitationCount":12,"externalIds":{"ArXiv":"2401.08887","DOI":"10.48550/arXiv.2401.08887"},
  "authors":[{"authorId":"1","name":"A"}],"venue":"Interspeech","url":"https://www.semanticscholar.org/paper/abc"}]}"#;

/// 정상 피드와 503 피드를 함께 부르면 결과는 남고 실패는 `Partial` 경고로 올라온다.
/// 0.2.x 는 이 실패를 조용히 버렸다.
#[tokio::test]
async fn rss_partial_failure_is_reported_not_swallowed() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/ok")).respond_with(ResponseTemplate::new(200).set_body_string(RSS)).mount(&server).await;
    Mock::given(method("GET")).and(path("/down")).respond_with(ResponseTemplate::new(503)).mount(&server).await;

    let mut engine = Engine::new();
    engine.register(Box::new(RssSource::new(vec![
        FeedSource::new("good", format!("{}/ok", server.uri())),
        FeedSource::new("bad", format!("{}/down", server.uri())),
    ])));
    let report = engine.search(SearchQuery::from_text("agentic", 5)).await;

    assert_eq!(report.docs.len(), 1, "the healthy feed still returns its documents");
    let partial: Vec<_> = report.warnings.iter().filter(|w| w.kind == WarningKind::Partial).collect();
    assert_eq!(partial.len(), 1);
    assert!(partial[0].message.contains("bad") && partial[0].message.contains("503"), "{}", partial[0].message);
    assert!(partial[0].is_failure(), "a partial failure keeps the report out of the cache");
}

/// 경로 대소문자가 다른 두 글은 다른 문서이고, 같은 목록에 세 번 나온 글은 한 번만 기여한다.
/// 0.2.x 는 두 글을 합치고, 반복된 글의 점수를 약 세 배(0.0484)로 부풀렸다.
#[tokio::test]
async fn url_case_and_repeated_items_in_one_feed() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/f")).respond_with(ResponseTemplate::new(200).set_body_string(RSS_CASE)).mount(&server).await;

    let mut engine = Engine::new();
    engine.register(Box::new(RssSource::new(vec![FeedSource::new("f", format!("{}/f", server.uri()))])));
    let report = engine.search(SearchQuery::from_text("agentic", 10)).await;

    assert_eq!(report.docs.len(), 2, "/ABC and /abc are different documents");
    let one = 1.0 / (60.0 + 1.0);
    for d in &report.docs {
        assert!(d.score.fused <= one + 1e-12, "{} scored {} (> one contribution {one})", d.url, d.score.fused);
    }
}

/// 429 가 계속되면 예산 안에서만 기다리고 RateLimit 으로 끝낸다(타임아웃으로 번지지 않는다).
#[tokio::test]
async fn retry_budget_stops_before_the_engine_timeout() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "30"))
        .mount(&server)
        .await;

    let src = ArxivSource::new()
        .with_base_url(format!("{}/api/query", server.uri()))
        .with_retry_budget(Duration::from_secs(2));
    let t0 = Instant::now();
    let err = src.search(&SearchQuery::from_text("x", 5)).await.unwrap_err();
    assert!(matches!(err, FetchError::RateLimit(_)), "{err:?}");
    assert!(t0.elapsed() < Duration::from_secs(2), "a 30 s Retry-After must not be slept through");

    let mut engine = Engine::new();
    engine.register(Box::new(
        ArxivSource::new().with_base_url(format!("{}/api/query", server.uri())).with_retry_budget(Duration::ZERO),
    ));
    let report = engine.search(SearchQuery::from_text("x", 5)).await;
    assert_eq!(report.warnings[0].kind, WarningKind::RateLimited);
}

/// 본문이 상한을 넘으면 받다가 멈추고 에러를 낸다.
#[tokio::test]
async fn oversized_body_is_rejected() {
    let server = MockServer::start().await;
    let big = "x".repeat(9 * 1024 * 1024);
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_string(big)).mount(&server).await;
    let src = ArxivSource::new().with_base_url(format!("{}/api/query", server.uri()));
    let err = src.search(&SearchQuery::from_text("x", 5)).await.unwrap_err();
    assert!(err.to_string().contains("exceeds"), "{err}");
}

/// 기간과 정렬이 arXiv 질의로 실제로 나간다. 인용순은 적합도순으로 대신하고 그 사실을 알린다.
#[tokio::test]
async fn arxiv_sends_date_clause_and_reports_citation_fallback() {
    use chrono::TimeZone;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(query_param("sortBy", "relevance"))
        .and(query_param("search_query", "(all:whisper) AND submittedDate:[202601010000 TO 202603310000]"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ATOM))
        .mount(&server)
        .await;

    let from = chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let to = chrono::Utc.with_ymd_and_hms(2026, 3, 31, 0, 0, 0).unwrap();
    let q = SearchQuery::from_text("whisper", 5).with_sort(SortOrder::Citations).with_dates(Some(from), Some(to));
    let src = ArxivSource::new().with_base_url(format!("{}/api/query", server.uri()));
    let out = src.search_with_notes(&q).await.expect("the mock only matches the expected query");
    assert_eq!(out.docs.len(), 1);
    assert_eq!(out.notes.len(), 1);
    assert_eq!(out.notes[0].kind, WarningKind::Notice);
    assert!(out.notes[0].message.contains("relevance order"));
}

/// Semantic Scholar: 인용순은 대량 검색으로, 키와 기간과 하한이 질의에 실린다.
#[tokio::test]
async fn semantic_scholar_bulk_query_carries_sort_window_and_key() {
    use chrono::TimeZone;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/paper/search/bulk"))
        .and(query_param("sort", "citationCount:desc"))
        .and(query_param("publicationDateOrYear", "2024-01-01:"))
        .and(query_param("minCitationCount", "50"))
        .and(query_param("fieldsOfStudy", "Computer Science"))
        .and(header("x-api-key", "k"))
        .respond_with(ResponseTemplate::new(200).set_body_string(S2))
        .mount(&server)
        .await;

    let src = SemanticScholarSource::new()
        .with_base_url(server.uri())
        .with_api_key("k")
        .with_min_citations(50)
        .with_fields_of_study(vec!["Computer Science".to_string()]);
    let from = chrono::Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
    let q = SearchQuery::from_text("\"speaker diarization\"", 10).with_sort(SortOrder::Citations).with_dates(Some(from), None);
    let docs = src.search(&q).await.expect("bulk search");
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].source, SourceKind::Scholar);
    assert_eq!(docs[0].extra.get("citationCount"), Some(&serde_json::json!(90)));
}

/// 적합도순은 적합도 검색 엔드포인트로 간다.
#[tokio::test]
async fn semantic_scholar_relevance_uses_the_relevance_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/paper/search"))
        .and(query_param("limit", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_string(S2))
        .mount(&server)
        .await;
    let src = SemanticScholarSource::new().with_base_url(server.uri());
    let q = SearchQuery::from_text("speaker diarization", 10).with_sort(SortOrder::Relevance);
    assert_eq!(src.search(&q).await.expect("relevance search").len(), 1);
}

/// 같은 논문을 arXiv(ID 만)와 Semantic Scholar(DOI 와 ID)가 돌려주면 하나로 합쳐지고, 인용 수가
/// 대표 문서로 넘어온다. 대표는 먼저 등록한 소스의 문서다.
#[tokio::test]
async fn arxiv_and_semantic_scholar_merge_into_one_document() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/query")).respond_with(ResponseTemplate::new(200).set_body_string(ATOM)).mount(&server).await;
    Mock::given(method("GET")).and(path("/paper/search/bulk")).respond_with(ResponseTemplate::new(200).set_body_string(S2)).mount(&server).await;

    let mut engine = Engine::new();
    engine.register(Box::new(ArxivSource::new().with_base_url(format!("{}/api/query", server.uri()))));
    engine.register(Box::new(SemanticScholarSource::new().with_base_url(server.uri())));
    let report = engine.search(SearchQuery::from_text("diarization", 10)).await;

    assert_eq!(report.docs.len(), 1, "{:?}", report.warnings);
    let d = &report.docs[0];
    assert_eq!(d.source, SourceKind::Arxiv);
    assert!(d.sources.contains(&SourceKind::Scholar));
    assert_eq!(d.extra.get("citationCount"), Some(&serde_json::json!(90)));
    assert_eq!(d.identity.doi.as_deref(), Some("10.48550/arXiv.2401.08887"));
}
