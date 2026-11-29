//! 문서 정체성과 중복 제거.
//!
//! 두 단계다. (1) **정체성 병합**: DOI, arXiv ID, 정규 URL 중 하나라도 같으면 같은 문서다. 키를
//! 간선으로 보고 연결요소를 구하므로, DOI 만 아는 기록과 arXiv ID 만 아는 기록이 둘을 다 아는
//! 기록을 거쳐 하나로 묶이고, **입력 순서가 달라도 같은 묶음이 나온다.** (2) **근접중복 병합**:
//! 식별자가 없어 놓친 것을 제목+요약의 MinHash 유사도로 잡는다. 이쪽은 추정이라 보수적으로 한다.
//! 강한 식별자가 서로 다르면 합치지 않고, 대표 문서와 직접 비슷할 때만 합친다(연쇄 병합 없음).

use std::collections::HashMap;

use crate::model::Document;

/// DOI 를 비교용으로 정규화한다. `https://doi.org/`, `doi:` 접두를 떼고 소문자로 만든다
/// (DOI 는 대소문자를 구분하지 않는다).
pub fn normalize_doi(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_lowercase();
    for prefix in ["https://doi.org/", "http://doi.org/", "https://dx.doi.org/", "http://dx.doi.org/", "doi:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_string();
        }
    }
    if s.starts_with("10.") && s.contains('/') {
        Some(s)
    } else {
        None
    }
}

/// arXiv ID 를 비교용으로 정규화한다. `arXiv:` 접두와 버전 접미사(`v2`)를 떼고 소문자로 만든다.
/// 구식 식별자(`math.GT/0309136v1`)도 버전만 뗀다.
pub fn normalize_arxiv_id(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_lowercase();
    if let Some(rest) = s.strip_prefix("arxiv:") {
        s = rest.trim().to_string();
    }
    if let Some(pos) = s.rfind('v') {
        if pos > 0 && pos + 1 < s.len() && s[pos + 1..].chars().all(|c| c.is_ascii_digit()) {
            s.truncate(pos);
        }
    }
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// `10.48550/arxiv.2401.08887` -> `2401.08887`. arXiv 가 DataCite 로 발급한 DOI 는 arXiv ID 와
/// 같은 정체성이다.
pub fn arxiv_id_from_doi(doi: &str) -> Option<String> {
    let lower = normalize_doi(doi)?;
    let rest = lower.strip_prefix("10.48550/arxiv.")?;
    normalize_arxiv_id(rest)
}

/// 문서 정체성 키 하나 — 우선순위: DOI -> arXiv ID -> canonical URL -> 제목 해시.
/// 병합에는 [`identity_keys`] 전체를 쓴다. 이 함수는 동점 정렬 같은 결정적 표시용이다.
pub fn identity_key(d: &Document) -> String {
    identity_keys(d).into_iter().next().unwrap_or_default()
}

/// 문서가 가진 모든 정체성 키. 하나라도 겹치면 같은 문서다. 제목 해시는 다른 식별자가 하나도
/// 없을 때만 쓴다.
///
/// URL 키는 정규 URL 을 **그대로** 쓴다. 호스트는 URL 파서가 이미 소문자로 만들고, 경로와 쿼리는
/// 대소문자를 구분하므로(`/ABC` 와 `/abc` 는 다른 문서일 수 있다) 통째로 소문자화하지 않는다.
pub fn identity_keys(d: &Document) -> Vec<String> {
    let mut keys = Vec::with_capacity(3);
    if let Some(doi) = d.identity.doi.as_deref().and_then(normalize_doi) {
        if let Some(ax) = arxiv_id_from_doi(&doi) {
            keys.push(format!("arxiv:{ax}"));
        } else {
            keys.push(format!("doi:{doi}"));
        }
    }
    if let Some(ax) = d.identity.arxiv_id.as_deref().and_then(normalize_arxiv_id) {
        let k = format!("arxiv:{ax}");
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    if let Some(u) = d.identity.canonical_url.as_deref().filter(|u| !u.is_empty()) {
        keys.push(format!("url:{u}"));
    }
    if keys.is_empty() {
        keys.push(format!("title:{}", d.identity.title_hash));
    }
    keys
}

/// 강한 식별자가 서로 달라 같은 문서일 수 없는가. arXiv ID 가 둘 다 있고 다르거나, (arXiv 발급이
/// 아닌) DOI 가 둘 다 있고 다르면 충돌이다. 한쪽에만 있는 식별자는 충돌이 아니다(프리프린트와
/// 게재본은 서로 다른 종류의 식별자를 가진다).
pub fn identities_conflict(a: &Document, b: &Document) -> bool {
    let ax = |d: &Document| {
        d.identity
            .arxiv_id
            .as_deref()
            .and_then(normalize_arxiv_id)
            .or_else(|| d.identity.doi.as_deref().and_then(arxiv_id_from_doi))
    };
    let doi = |d: &Document| {
        d.identity.doi.as_deref().and_then(normalize_doi).filter(|x| arxiv_id_from_doi(x).is_none())
    };
    matches!((ax(a), ax(b)), (Some(x), Some(y)) if x != y)
        || matches!((doi(a), doi(b)), (Some(x), Some(y)) if x != y)
}

/// 정체성 키의 연결요소로 문서를 묶는다. 반환값의 i 번째는 문서 i 가 속한 묶음의 **대표 인덱스**
/// (묶음에서 가장 앞선 문서)다. 묶음은 입력 순서와 무관하게 같고, 대표만 입력 순서를 따른다.
pub fn group_by_identity(docs: &[Document]) -> Vec<usize> {
    let n = docs.len();
    let mut uf = UnionFind::new(n);
    let mut owner: HashMap<String, usize> = HashMap::new();
    for (i, d) in docs.iter().enumerate() {
        for k in identity_keys(d) {
            match owner.get(&k) {
                Some(&j) => uf.union(i, j),
                None => {
                    owner.insert(k, i);
                }
            }
        }
    }
    let mut first_of_root: HashMap<usize, usize> = HashMap::new();
    let roots: Vec<usize> = (0..n).map(|i| uf.find(i)).collect();
    for (i, &r) in roots.iter().enumerate() {
        first_of_root.entry(r).or_insert(i);
    }
    roots.iter().map(|r| first_of_root[r]).collect()
}

/// 중복 문서를 base 로 병합한다. 비어 있는 필드를 채우고, 기여 소스를 누적하고, 원본을 보존한다.
pub fn merge_docs(base: &mut Document, other: Document) {
    if base.summary.is_none() {
        base.summary = other.summary;
    }
    if base.content.is_none() {
        base.content = other.content;
    }
    if base.published_at.is_none() {
        base.published_at = other.published_at;
    }
    if base.authors.is_empty() {
        base.authors = other.authors;
    }
    if base.language.is_none() {
        base.language = other.language;
    }
    if base.identity.doi.is_none() {
        base.identity.doi = other.identity.doi;
    }
    if base.identity.arxiv_id.is_none() {
        base.identity.arxiv_id = other.identity.arxiv_id;
    }
    if base.identity.canonical_url.is_none() {
        base.identity.canonical_url = other.identity.canonical_url;
    }
    for s in other.sources {
        if !base.sources.contains(&s) {
            base.sources.push(s);
        }
    }
    for t in other.tags {
        if !base.tags.contains(&t) {
            base.tags.push(t);
        }
    }
    for (k, v) in other.extra {
        base.extra.entry(k).or_insert(v);
    }
}

/// 묶음 대표 인덱스대로 문서를 병합한다. 대표의 등장 순서를 보존한다.
pub(crate) fn merge_groups(docs: Vec<Document>, group_of: &[usize]) -> Vec<Document> {
    let mut slots: Vec<Option<Document>> = docs.into_iter().map(Some).collect();
    for i in 0..slots.len() {
        let base = group_of[i];
        if base != i {
            if let Some(other) = slots[i].take() {
                if let Some(b) = slots[base].as_mut() {
                    merge_docs(b, other);
                }
            }
        }
    }
    slots.into_iter().flatten().collect()
}

/// 정체성으로 중복을 병합한다. 처음 등장 순서를 보존한다(순위는 호출자/융합이 별도로 정한다).
pub fn dedup(docs: Vec<Document>) -> Vec<Document> {
    let groups = group_by_identity(&docs);
    merge_groups(docs, &groups)
}

const MINHASH_N: usize = 64;
const LSH_BANDS: usize = 16;

/// MinHash-LSH 근접중복 병합. 정체성 식별자가 없어 정확 중복제거가 놓친 near-dup(같은 기사의
/// 신디케이션, 식별자 없는 프리프린트 사본)을 제목+요약 shingle 의 MinHash 유사도로 잡는다.
///
/// LSH 밴딩은 **후보를 추리는 데만** 쓴다. 병합은 세 조건을 모두 볼 때만 한다.
/// - 대표 문서(상위 순위)와의 서명 유사도가 `threshold` 이상이다. 대표를 거치지 않은 연쇄
///   병합은 하지 않는다(A~B, B~C 라고 A 와 C 를 합치지 않는다).
/// - 강한 식별자가 충돌하지 않는다([`identities_conflict`]). 제목과 초록이 같아도 DOI 나 arXiv ID 가
///   서로 다르면 다른 문서로 남긴다.
/// - 상위 순위(작은 인덱스)가 대표다.
pub fn near_dedup(docs: Vec<Document>, threshold: f64) -> Vec<Document> {
    let n = docs.len();
    if n < 2 {
        return docs;
    }
    let sigs: Vec<[u64; MINHASH_N]> = docs.iter().map(minhash_sig).collect();

    let rows = MINHASH_N / LSH_BANDS;
    let mut buckets: HashMap<(usize, u64), Vec<usize>> = HashMap::new();
    // base_of[i] = i 가 합쳐질 대표. 대표는 자기 자신.
    let mut base_of: Vec<usize> = (0..n).collect();
    for i in 0..n {
        let mut band_keys = Vec::with_capacity(LSH_BANDS);
        for b in 0..LSH_BANDS {
            let band = &sigs[i][b * rows..(b + 1) * rows];
            let mut bytes = Vec::with_capacity(rows * 8);
            for v in band {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            band_keys.push((b, crate::normalize::fnv1a_64(&bytes)));
        }
        // 앞선 문서 중 후보(같은 밴드 버킷)이고 그 자신이 대표인 것만 본다. 가장 앞선 것을 고른다.
        let mut best: Option<usize> = None;
        for key in &band_keys {
            if let Some(idxs) = buckets.get(key) {
                for &j in idxs {
                    if base_of[j] == j
                        && best.is_none_or(|b| j < b)
                        && sig_similarity(&sigs[i], &sigs[j]) >= threshold
                        && !identities_conflict(&docs[i], &docs[j])
                    {
                        best = Some(j);
                    }
                }
            }
        }
        if let Some(j) = best {
            base_of[i] = j;
        }
        for key in band_keys {
            buckets.entry(key).or_default().push(i);
        }
    }
    merge_groups(docs, &base_of)
}

fn shingles(d: &Document) -> Vec<String> {
    let mut text = d.title.clone();
    if let Some(s) = &d.summary {
        text.push(' ');
        text.push_str(s);
    }
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(|c| c.to_lowercase())
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() < 2 {
        return words;
    }
    words.windows(2).map(|w| format!("{} {}", w[0], w[1])).collect()
}

fn minhash_sig(d: &Document) -> [u64; MINHASH_N] {
    let sh = shingles(d);
    if sh.is_empty() {
        // shingle 이 없으면 URL 로 고유 시그니처를 만들어 서로 충돌하지 않게 한다.
        let seed = crate::normalize::fnv1a_64(d.url.as_bytes());
        let mut sig = [0u64; MINHASH_N];
        for (i, slot) in sig.iter_mut().enumerate() {
            *slot = seed.wrapping_add(i as u64);
        }
        return sig;
    }
    let mut sig = [u64::MAX; MINHASH_N];
    for s in &sh {
        let base = crate::normalize::fnv1a_64(s.as_bytes());
        for (i, slot) in sig.iter_mut().enumerate() {
            let a = (i as u64).wrapping_mul(0x9E3779B97F4A7C15) | 1;
            let b = (i as u64).wrapping_mul(0xBF58476D1CE4E5B9).wrapping_add(0x2B);
            let h = base.wrapping_mul(a).wrapping_add(b);
            if h < *slot {
                *slot = h;
            }
        }
    }
    sig
}

fn sig_similarity(a: &[u64; MINHASH_N], b: &[u64; MINHASH_N]) -> f64 {
    let eq = a.iter().zip(b.iter()).filter(|(x, y)| x == y).count();
    eq as f64 / MINHASH_N as f64
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self { parent: (0..n).collect() }
    }
    fn find(&mut self, x: usize) -> usize {
        let mut r = x;
        while self.parent[r] != r {
            r = self.parent[r];
        }
        let mut cur = x;
        while self.parent[cur] != r {
            let next = self.parent[cur];
            self.parent[cur] = r;
            cur = next;
        }
        r
    }
    fn union(&mut self, x: usize, y: usize) {
        let (rx, ry) = (self.find(x), self.find(y));
        if rx != ry {
            self.parent[rx] = ry;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DocIdentity, Document, Score, SourceKind};
    use std::collections::HashMap;

    fn make_doc(arxiv: Option<&str>, url: Option<&str>, title_hash: u64, source: SourceKind) -> Document {
        Document {
            identity: DocIdentity {
                doi: None,
                arxiv_id: arxiv.map(|s| s.to_string()),
                canonical_url: url.map(|s| s.to_string()),
                title_hash,
            },
            source,
            title: "t".to_string(),
            url: url.unwrap_or("http://x").to_string(),
            authors: Vec::new(),
            published_at: None,
            fetched_at: chrono::Utc::now(),
            summary: None,
            content: None,
            language: None,
            tags: Vec::new(),
            sources: vec![source],
            score: Score::default(),
            extra: HashMap::new(),
        }
    }

    fn ident(doi: Option<&str>, arxiv: Option<&str>, title: &str) -> Document {
        let mut d = make_doc(arxiv, None, crate::normalize::title_hash(title), SourceKind::Scholar);
        d.identity.doi = doi.map(|s| s.to_string());
        d.title = title.to_string();
        d
    }

    #[test]
    fn grouping_is_independent_of_input_order() {
        // A 는 DOI 만, B 는 arXiv ID 만, C 는 둘 다. 어느 순서로 와도 한 묶음이어야 한다.
        let a = || ident(Some("10.1000/j.1"), None, "a");
        let b = || ident(None, Some("2401.00001"), "b");
        let c = || ident(Some("10.1000/j.1"), Some("2401.00001"), "c");
        assert_eq!(dedup(vec![a(), b(), c()]).len(), 1, "bridge record last");
        assert_eq!(dedup(vec![c(), a(), b()]).len(), 1, "bridge record first");
        assert_eq!(dedup(vec![b(), c(), a()]).len(), 1, "bridge record in the middle");
    }

    #[test]
    fn url_path_case_is_significant() {
        let docs = vec![
            make_doc(None, Some("https://example.org/ABC"), 1, SourceKind::Blog),
            make_doc(None, Some("https://example.org/abc"), 1, SourceKind::Blog),
        ];
        assert_eq!(dedup(docs).len(), 2, "different paths are different documents");
    }

    #[test]
    fn normalizes_doi_and_arxiv_forms() {
        assert_eq!(normalize_doi("https://doi.org/10.1109/ABC.2025.1").as_deref(), Some("10.1109/abc.2025.1"));
        assert_eq!(normalize_doi("doi:10.1000/x").as_deref(), Some("10.1000/x"));
        assert_eq!(normalize_doi("not a doi"), None);
        assert_eq!(normalize_arxiv_id("arXiv:2401.08887v3").as_deref(), Some("2401.08887"));
        assert_eq!(normalize_arxiv_id("math.GT/0309136v1").as_deref(), Some("math.gt/0309136"));
        assert_eq!(arxiv_id_from_doi("https://doi.org/10.48550/arXiv.2401.08887").as_deref(), Some("2401.08887"));
        let a = ident(Some("https://doi.org/10.1000/J.1"), None, "a");
        let b = ident(Some("10.1000/j.1"), None, "b");
        assert_eq!(dedup(vec![a, b]).len(), 1, "DOI spelling variants merge");
    }

    #[test]
    fn near_dedup_keeps_documents_with_conflicting_identifiers() {
        let text = "a study of speaker diarization with self supervised learning models";
        let mut a = ident(Some("10.1000/j.1"), None, text);
        let mut b = ident(Some("10.1000/j.2"), None, text);
        a.summary = Some(text.to_string());
        b.summary = Some(text.to_string());
        assert_eq!(near_dedup(vec![a, b], 0.7).len(), 2, "same text, different DOI: keep both");

        let mut p = ident(None, Some("2401.00001"), text);
        let mut j = ident(Some("10.1000/j.1"), None, text);
        p.summary = Some(text.to_string());
        j.summary = Some(text.to_string());
        assert_eq!(near_dedup(vec![p, j], 0.7).len(), 1, "preprint and published version may merge");
    }

    #[test]
    fn near_dedup_does_not_chain_through_intermediates() {
        // 대표(첫 문서)와 직접 비슷한 것만 합친다. 식별자 충돌이 있는 중간 문서를 거쳐 합쳐지지 않는다.
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let mk = |arxiv: &str| {
            let mut d = ident(None, Some(arxiv), text);
            d.summary = Some(text.to_string());
            d
        };
        let mut plain = ident(None, None, text);
        plain.summary = Some(text.to_string());
        // 0: arXiv X, 1: 식별자 없음(0 에 합쳐짐), 2: arXiv Y(0 과 충돌, 1 은 이미 대표가 아님).
        let out = near_dedup(vec![mk("2401.00001"), plain, mk("2401.00002")], 0.7);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn merges_same_arxiv_id_across_sources() {
        let docs = vec![
            make_doc(Some("2301.00001"), None, 1, SourceKind::Arxiv),
            make_doc(Some("2301.00001"), None, 1, SourceKind::Blog),
        ];
        let out = dedup(docs);
        assert_eq!(out.len(), 1);
        assert!(out[0].sources.contains(&SourceKind::Arxiv));
        assert!(out[0].sources.contains(&SourceKind::Blog));
    }

    #[test]
    fn merges_same_canonical_url() {
        let docs = vec![
            make_doc(None, Some("https://e.com/a"), 1, SourceKind::News),
            make_doc(None, Some("https://e.com/a"), 2, SourceKind::Blog),
        ];
        assert_eq!(dedup(docs).len(), 1);
    }

    #[test]
    fn keeps_distinct_documents() {
        let docs = vec![
            make_doc(Some("2301.00001"), None, 1, SourceKind::Arxiv),
            make_doc(Some("2302.99999"), None, 2, SourceKind::Arxiv),
        ];
        assert_eq!(dedup(docs).len(), 2);
    }

    fn make_titled(title: &str, source: SourceKind) -> Document {
        let mut d = make_doc(None, Some(&format!("http://x/{}", title.replace(' ', "-"))), 0, source);
        d.title = title.to_string();
        d
    }

    #[test]
    fn near_dedup_merges_similar_titles() {
        // 정체성 식별자가 다르고 제목 해시도 다르지만(서로 다른 제목), 의미상 거의 같은 두 문서.
        let docs = vec![
            make_titled("alpha beta gamma delta", SourceKind::Arxiv),
            make_titled("alpha beta gamma delta epsilon", SourceKind::Blog),
        ];
        let out = near_dedup(docs, 0.5);
        assert_eq!(out.len(), 1);
        assert!(out[0].sources.contains(&SourceKind::Arxiv));
        assert!(out[0].sources.contains(&SourceKind::Blog));
    }

    #[test]
    fn near_dedup_keeps_unrelated_titles() {
        let docs = vec![
            make_titled("alpha beta gamma delta", SourceKind::Arxiv),
            make_titled("completely different words here", SourceKind::Blog),
        ];
        assert_eq!(near_dedup(docs, 0.5).len(), 2);
    }
}
