//! 순위 융합 + 2차 신호. 이종 소스의 점수는 비교 불가하므로 점수를 더하지 않고
//! RRF(Reciprocal Rank Fusion, 순위 융합)로 1차 정렬한다. 그 위에 신선도·출처 신뢰도를
//! 2차 가중·타이브레이커로 결합한다. 같은 입력 결과 집합은 항상 같은 순위(결정적).

use std::cmp::Ordering;
use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::dedup::{group_by_identity, identity_key, merge_groups};
use crate::model::{Document, SourceKind};

/// RRF 관례 상수.
pub const DEFAULT_RRF_K: f64 = 60.0;

/// 소스별 순서가 보존된 결과 묶음을 받아 RRF 융합 + 정체성 병합한 뒤, 2차 신호로 정렬한다.
///
/// 같은 문서가 여러 소스에 등장하면 각 소스에서의 순위 기여가 합산되어 위로 올라간다.
pub fn fuse(per_source: Vec<Vec<Document>>, k: f64) -> Vec<Document> {
    fuse_weighted(per_source.into_iter().map(|l| (1.0, l)).collect(), k)
}

/// 소스별 가중치를 둔 RRF. 한 목록의 기여는 `weight / (k + rank + 1)` 이다.
///
/// 균일 가중 RRF 는 모든 소스를 같은 값으로 친다. 소스의 질이 질의마다 다르면 약한 소스가 강한
/// 소스의 상위 결과를 밀어낸다. 호출자가 소스의 상대 신뢰를 알면 가중치로 넘긴다.
///
/// 계약:
/// - 가중치 1.0 이면 [`fuse`] 와 같다. **가중치 0 은 점수 기여만 끈다.** 그 목록의 문서는 결과에
///   남고(다른 목록과 병합되면 메타데이터도 합쳐진다) 융합 점수에 더해지는 것이 0 이다. 소스를
///   아예 빼려면 등록하지 않는다. 음수와 유한하지 않은 값은 0 으로 본다.
/// - `k` 가 0 이하이거나 유한하지 않으면 [`DEFAULT_RRF_K`] 를 쓴다.
/// - **한 목록 안에서 같은 문서는 한 번만 기여한다**(가장 높은 순위). 피드가 같은 글을 세 번
///   싣는다고 점수가 세 배가 되지 않는다. 서로 다른 목록의 기여는 더한다.
/// - 결과는 입력이 같으면 항상 같다. 동점은 융합 점수, 신선도, 게재일, 정체성 키 순으로 가른다.
pub fn fuse_weighted(per_source: Vec<(f64, Vec<Document>)>, k: f64) -> Vec<Document> {
    fuse_weighted_at(per_source, k, Utc::now())
}

/// [`fuse_weighted`] 의 시계 고정판(테스트와 재현용). 신선도 점수는 `now` 기준이다.
pub fn fuse_weighted_at(per_source: Vec<(f64, Vec<Document>)>, k: f64, now: DateTime<Utc>) -> Vec<Document> {
    let k = if k.is_finite() && k > 0.0 { k } else { DEFAULT_RRF_K };

    // 전부 한 줄로 펴고(목록 번호와 순위를 기억) 정체성 연결요소로 묶는다.
    let mut flat: Vec<Document> = Vec::new();
    let mut origin: Vec<(usize, usize, f64)> = Vec::new(); // (목록, 순위, 가중치)
    for (li, (weight, list)) in per_source.into_iter().enumerate() {
        let weight = if weight.is_finite() { weight.max(0.0) } else { 0.0 };
        for (rank, doc) in list.into_iter().enumerate() {
            origin.push((li, rank, weight));
            flat.push(doc);
        }
    }
    let groups = group_by_identity(&flat);

    // 묶음마다 목록별 최고 순위 하나만 기여한다.
    let mut best_rank: HashMap<(usize, usize), (usize, f64)> = HashMap::new(); // (묶음, 목록) -> (순위, 가중치)
    for (i, &(li, rank, w)) in origin.iter().enumerate() {
        best_rank
            .entry((groups[i], li))
            .and_modify(|e| {
                if rank < e.0 {
                    *e = (rank, w);
                }
            })
            .or_insert((rank, w));
    }
    let mut fused: HashMap<usize, f64> = HashMap::new();
    let mut contribs: Vec<(usize, usize, f64)> =
        best_rank.into_iter().map(|((g, li), (rank, w))| (g, li, w / (k + rank as f64 + 1.0))).collect();
    // 부동소수 합은 더하는 순서에 따라 끝자리가 달라진다. 순서를 고정한다.
    contribs.sort_by_key(|c| (c.0, c.1));
    for (g, _, c) in contribs {
        *fused.entry(g).or_insert(0.0) += c;
    }

    let reps: Vec<usize> = (0..flat.len()).filter(|&i| groups[i] == i).collect();
    let mut docs = merge_groups(flat, &groups);
    for (d, rep) in docs.iter_mut().zip(reps) {
        d.score.fused = fused.get(&rep).copied().unwrap_or(0.0);
        d.score.freshness = freshness_score(d.published_at, now);
        // 어댑터가 피드별 reliability 로 미리 authority 를 설정했으면 존중, 아니면 SourceKind 기본값.
        if d.score.authority == 0.0 {
            d.score.authority = authority_score(d.source);
        }
    }

    docs.sort_by(|a, b| {
        cmp_desc(a.score.fused, b.score.fused)
            .then_with(|| cmp_desc(a.score.freshness, b.score.freshness))
            .then_with(|| b.published_at.cmp(&a.published_at))
            .then_with(|| identity_key(a).cmp(&identity_key(b)))
    });
    docs
}

/// 신선도 점수 — 오늘 1.0 / 3일 0.8 / 7일 0.6 / 30일 0.3 / 그 이상 0.1 / 날짜 없음 0.0.
pub fn freshness_score(published: Option<DateTime<Utc>>, now: DateTime<Utc>) -> f64 {
    match published {
        None => 0.0,
        Some(dt) => {
            let days = now.signed_duration_since(dt).num_days();
            if days <= 0 {
                1.0
            } else if days <= 3 {
                0.8
            } else if days <= 7 {
                0.6
            } else if days <= 30 {
                0.3
            } else {
                0.1
            }
        }
    }
}

/// 출처 종류의 기본 점수(소스 종류 단위, 피드는 `FeedSource::with_reliability` 로 덮는다).
///
/// **정렬에는 쓰이지 않는다.** `Score::authority` 로 결과에 실릴 뿐이고, 순위는 융합 점수, 신선도,
/// 게재일이 정한다. 값은 소스 종류에 대한 대략의 사전 신뢰이지 개별 문서의 품질 판정이 아니다
/// (arXiv 에 올라와 있다는 것은 심사를 통과했다는 뜻이 아니다).
pub fn authority_score(source: SourceKind) -> f64 {
    match source {
        SourceKind::Arxiv => 0.90,
        SourceKind::Scholar => 0.88,
        SourceKind::Blog => 0.85,
        SourceKind::News => 0.80,
        SourceKind::Web => 0.55,
        SourceKind::Youtube => 0.45,
    }
}

fn cmp_desc(a: f64, b: f64) -> Ordering {
    b.partial_cmp(&a).unwrap_or(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DocIdentity, Document, Score};
    use std::collections::HashMap;

    fn doc(arxiv: &str, source: SourceKind) -> Document {
        Document {
            identity: DocIdentity {
                doi: None,
                arxiv_id: Some(arxiv.to_string()),
                canonical_url: None,
                title_hash: 0,
            },
            source,
            title: format!("title {arxiv}"),
            url: format!("http://arxiv.org/abs/{arxiv}"),
            authors: Vec::new(),
            published_at: None,
            fetched_at: Utc::now(),
            summary: None,
            content: None,
            language: None,
            tags: Vec::new(),
            sources: vec![source],
            score: Score::default(),
            extra: HashMap::new(),
        }
    }

    #[test]
    fn rrf_boosts_multi_source_docs_and_merges() {
        let a = vec![doc("1", SourceKind::Arxiv), doc("2", SourceKind::Arxiv)];
        let b = vec![doc("1", SourceKind::Blog), doc("3", SourceKind::Blog)];
        let out = fuse(vec![a, b], DEFAULT_RRF_K);

        // 1 은 두 소스에 모두 등장 -> 병합되어 한 번만, 그리고 최상위.
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].identity.arxiv_id.as_deref(), Some("1"));
        assert!(out[0].sources.contains(&SourceKind::Arxiv));
        assert!(out[0].sources.contains(&SourceKind::Blog));
        // 1 의 융합 점수는 단일 소스 문서보다 크다.
        assert!(out[0].score.fused > out[1].score.fused);
    }

    #[test]
    fn merges_doi_only_and_arxiv_only_views_of_one_paper() {
        // arXiv API 는 arXiv ID 만, 학술 그래프는 DOI(arXiv DataCite)와 arXiv ID 를 준다.
        let a = doc("2401.08887", SourceKind::Arxiv);
        let mut s = doc("x", SourceKind::Scholar);
        s.identity.arxiv_id = None;
        s.identity.doi = Some("10.48550/arXiv.2401.08887".to_string());
        s.extra.insert("citationCount".to_string(), serde_json::json!(90));
        let out = fuse(vec![vec![a], vec![s]], DEFAULT_RRF_K);
        assert_eq!(out.len(), 1, "same paper must merge across identifier types");
        assert_eq!(out[0].extra.get("citationCount"), Some(&serde_json::json!(90)));
        assert_eq!(out[0].sources.len(), 2);
    }

    #[test]
    fn a_document_repeated_in_one_list_contributes_once() {
        let single = fuse(vec![vec![doc("1", SourceKind::Blog)]], DEFAULT_RRF_K);
        let tripled = fuse(
            vec![vec![doc("1", SourceKind::Blog), doc("1", SourceKind::Blog), doc("1", SourceKind::Blog)]],
            DEFAULT_RRF_K,
        );
        assert_eq!(tripled.len(), 1);
        assert!((tripled[0].score.fused - single[0].score.fused).abs() < 1e-12, "no inflation inside a list");
    }

    #[test]
    fn list_order_does_not_change_the_result() {
        let a = || vec![doc("1", SourceKind::Arxiv), doc("2", SourceKind::Arxiv)];
        let b = || vec![doc("3", SourceKind::News), doc("1", SourceKind::News)];
        let now = Utc::now();
        let x = fuse_weighted_at(vec![(1.0, a()), (1.0, b())], DEFAULT_RRF_K, now);
        let y = fuse_weighted_at(vec![(1.0, b()), (1.0, a())], DEFAULT_RRF_K, now);
        let ids = |v: &[Document]| v.iter().map(|d| d.identity.arxiv_id.clone().unwrap()).collect::<Vec<_>>();
        assert_eq!(ids(&x), ids(&y));
        assert_eq!(x[0].score.fused, y[0].score.fused);
    }

    #[test]
    fn zero_weight_keeps_documents_but_adds_no_score() {
        let out = fuse_weighted(vec![(0.0, vec![doc("1", SourceKind::Web)])], DEFAULT_RRF_K);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].score.fused, 0.0);
        let bad_k = fuse_weighted(vec![(1.0, vec![doc("1", SourceKind::Web)])], -5.0);
        assert!((bad_k[0].score.fused - 1.0 / (DEFAULT_RRF_K + 1.0)).abs() < 1e-12);
    }

    #[test]
    fn weights_scale_a_sources_contribution() {
        let a = vec![doc("1", SourceKind::Arxiv)];
        let b = vec![doc("2", SourceKind::News)];
        let out = fuse_weighted(vec![(0.5, a), (1.0, b)], DEFAULT_RRF_K);
        assert_eq!(out[0].identity.arxiv_id.as_deref(), Some("2"), "the heavier source ranks first");
        assert!((out[0].score.fused - 2.0 * out[1].score.fused).abs() < 1e-12);
    }
}
