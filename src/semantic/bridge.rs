//! Semantic interpolation inside ONE index. Only the owner can attest a
//! direct reply. The candidate search walks those explicit edges only.
use super::Index;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, RandomState};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Method {
    #[cfg(test)]
    Off,
    #[cfg(test)]
    Midpoint,
    #[cfg(test)]
    Arc,
    #[cfg(test)]
    CorroboratedMidpoint,
    #[cfg(test)]
    StrictArc,
    Validated,
}

// For unit a,b,c, r=a.b, x=a.c and y=b.c. Invert the 2x2 Gram
// matrix of (a,b) to project c into their plane. The coefficients
// must both be positive to lie on the *short* arc. The squared length
// of the projection is cos² of the angular miss. No sampling or acos.
fn projection(r: f64, x: f64, y: f64) -> Option<(f64, f64)> {
    let det = 1. - r * r;
    if det < 1e-5 {
        return None;
    }
    let (a, b) = (x - r * y, y - r * x);
    if a <= 0. || b <= 0. {
        return None;
    }
    Some((b / (a + b), ((a * x + b * y) / det).clamp(0., 1.)))
}

/// Keep all three source IDs AND the path that made the candidate eligible.
/// This is a retrieval hint, never a reply, assertion or independent witness.
#[derive(Debug, PartialEq)]
struct Bridge<I> {
    pair: [I; 2],
    via: I,
    path: Vec<I>,
    score: f64,
}

#[derive(Default, Debug, PartialEq)]
pub struct Bridges<I>(BTreeMap<I, Vec<Bridge<I>>>);

impl<I: Copy + Ord> Bridges<I> {
    pub fn links<'a>(
        &'a self,
        id: I,
        live: impl Fn(I) -> bool + 'a,
    ) -> impl Iterator<Item = (I, f64)> + 'a {
        self.0
            .get(&id)
            .into_iter()
            .flatten()
            .filter(move |b| b.pair.iter().chain(&b.path).all(|&n| live(n)))
            .map(|b| (b.via, b.score))
    }

    /// Only actual seeds can nominate a bridge; inferences do not bootstrap
    /// further inferences. Repeated support cannot multiply the score.
    pub fn candidates(
        &self,
        seeds: impl IntoIterator<Item = I>,
        live: impl Fn(I) -> bool,
    ) -> Vec<I> {
        let mut hits = BTreeMap::<I, f64>::new();
        for seed in seeds {
            for (id, score) in self.links(seed, &live) {
                let w = hits.entry(id).or_default();
                *w = w.max(score);
            }
        }
        let mut ranked: Vec<_> = hits.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.into_iter().map(|p| p.0).collect()
    }
}

/// Distinct original content from both sides, plus information not already
/// present in either. Speaker names, model aliases and generated notes do
/// not count. All three term sets use the owner's chat-local salt.
fn corroborated(a: &BTreeSet<u64>, b: &BTreeSet<u64>, c: &BTreeSet<u64>) -> bool {
    c.iter().any(|w| a.contains(w) && !b.contains(w))
        && c.iter().any(|w| b.contains(w) && !a.contains(w))
        && c.iter().any(|w| !a.contains(w) && !b.contains(w))
}

pub(super) fn words(salt: &RandomState, text: &str) -> BTreeSet<u64> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.chars().count() >= 4)
        .take(128)
        .map(|s| salt.hash_one(s.to_lowercase()))
        .collect()
}

impl<I: Copy + Ord> Index<I> {
    pub fn bridges(&self, method: Method, anchors: impl IntoIterator<Item = (I, I)>) -> Bridges<I> {
        let mut result = Bridges(BTreeMap::new());
        #[cfg(test)]
        if method == Method::Off {
            return result;
        }
        if self.docs.len() < 3 {
            return result;
        }
        // Build adjacency exclusively from authenticated replies in this
        // snapshot. No lexical, vector, inferred, author or spatial edges.
        let anchors: Vec<_> = anchors
            .into_iter()
            .filter(|(a, b)| a != b && self.docs.contains_key(a) && self.docs.contains_key(b))
            .collect();
        let mut neighbors = BTreeMap::<I, Vec<I>>::new();
        for &(a, b) in &anchors {
            neighbors.entry(a).or_default().push(b);
            neighbors.entry(b).or_default().push(a);
        }
        for (a, b) in anchors {
            // Bounded BFS first. A disconnected point cannot even participate
            // in the scoring pool, regardless of its cosine similarity.
            let mut pool = vec![(a, 0), (b, 1)];
            let mut cursor = 0;
            while cursor < pool.len() && pool.len() < 26 {
                for &n in neighbors[&pool[cursor].0].iter().rev() {
                    if !pool.iter().any(|p| p.0 == n) {
                        pool.push((n, cursor));
                        if pool.len() == 26 {
                            break;
                        }
                    }
                }
                cursor += 1;
            }
            if pool.len() == 2 {
                continue;
            }
            let r = f64::from(self.similarity(a, b).unwrap());
            let chord = (2. * (1. + r)).max(1e-5).sqrt();
            let mut best: Option<Bridge<I>> = None;
            for (position, &(c, _)) in pool.iter().enumerate().skip(2) {
                // Cheap independent corroboration can prune before vector work.
                let validate = method == Method::Validated;
                #[cfg(test)]
                let validate =
                    validate || matches!(method, Method::CorroboratedMidpoint | Method::StrictArc);
                if validate
                    && !corroborated(
                        &self.docs[&a].words,
                        &self.docs[&b].words,
                        &self.docs[&c].words,
                    )
                {
                    continue;
                }
                let x = f64::from(self.similarity(a, c).unwrap());
                let y = f64::from(self.similarity(b, c).unwrap());
                if x.min(y) < 0.32 {
                    continue;
                }
                let score = match method {
                    #[cfg(test)]
                    Method::Off => unreachable!(),
                    #[cfg(test)]
                    Method::Midpoint | Method::CorroboratedMidpoint => (x + y) / chord,
                    _ => {
                        let Some((t, fit)) = projection(r, x, y) else {
                            continue;
                        };
                        // Accept an ordinary dense match to the normalized
                        // midpoint, or a stronger off-centre match along the
                        // interior arc. Both require positive projection and
                        // exclude near copies of either endpoint.
                        let middle = method == Method::Validated && (x + y) / chord >= 0.64;
                        if x.max(y) >= 0.92
                            || (!middle && (!(0.18..=0.82).contains(&t) || fit < 0.49))
                        {
                            continue;
                        }
                        if middle {
                            (x + y) / chord
                        } else {
                            fit.sqrt()
                        }
                    }
                };
                if best
                    .as_ref()
                    .is_none_or(|old| score > old.score || score == old.score && c < old.via)
                {
                    let mut path = vec![];
                    let mut i = position;
                    while i >= 2 {
                        path.push(pool[i].0);
                        i = pool[i].1;
                    }
                    best = Some(Bridge {
                        pair: [a, b],
                        via: c,
                        path,
                        score,
                    });
                }
            }
            if let Some(edge) = best {
                result.0.entry(a).or_default().push(Bridge {
                    path: edge.path.clone(),
                    ..edge
                });
                result.0.entry(b).or_default().push(edge);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_reply_path_can_authorize_scoring_and_all_its_sources_must_survive() {
        let mut index = Index::default();
        let s = 0.5_f32.sqrt();
        for (id, vector, words) in [
            (1, [1., 0., 0.], vec![1]),
            (2, [0., 1., 0.], vec![2]),
            (3, [0., 0., 1.], vec![3]),
            (4, [s, s, 0.], vec![1, 2, 4]),
            (5, [s, s, 0.], vec![1, 2, 5]),
        ] {
            index.insert(
                id,
                super::super::Entry {
                    vector: ndarray::Array1::from(vector.to_vec()),
                    words: words.into_iter().collect(),
                    at: 0,
                    tendency: None,
                },
            );
        }
        // 4 is an exact duplicate of 5 with a lower tie-breaking ID; even
        // the ordinary dense graph links it, but it has no Signal reply.
        assert!(index.links(4).any(|p| p.0 == 5));
        for method in [Method::Midpoint, Method::Arc, Method::Validated] {
            let bridges = index.bridges(method, [(1, 2), (2, 3), (3, 5)]);
            assert_eq!(bridges.candidates([1, 2], |_| true), vec![5]);
            assert!(bridges.candidates([4], |_| true).is_empty());
            for missing in [1, 2, 3, 5] {
                assert!(bridges.candidates([1], |n| n != missing).is_empty());
            }
            assert!(index
                .bridges(method, [(1, 2), (3, 5)])
                .candidates([1], |_| true)
                .is_empty());
        }
        index.docs.get_mut(&5).unwrap().words.remove(&5);
        assert!(index
            .bridges(Method::Validated, [(1, 2), (2, 3), (3, 5)])
            .candidates([1], |_| true)
            .is_empty());
    }

    #[test]
    fn projection_distinguishes_interior_from_extension_and_out_of_plane() {
        let s = 0.5_f64.sqrt();
        let (t, fit) = projection(0., s, s).unwrap();
        assert_eq!(t, 0.5);
        assert!((fit - 1.).abs() < 1e-10);
        assert_eq!(projection(0., 0.5, 0.5), Some((0.5, 0.5)));
        assert!(projection(0.8, 0.9, 0.6).is_none());
        assert!(projection(1., 1., 1.).is_none());
        assert!(projection(-1., 0., 0.).is_none());
        let (t, fit) = projection(0.4, 0.5, 0.7).unwrap();
        let (back, reverse) = projection(0.4, 0.7, 0.5).unwrap();
        assert!((t + back - 1.).abs() < 1e-10 && (fit - reverse).abs() < 1e-10);
    }
}
