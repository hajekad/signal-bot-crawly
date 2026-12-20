//! Shared immutable weights; each thread of conversation owns its own Index.
//! Inputs are opened one at a time by the owner. Only source IDs wait in line.
mod bridge;
mod encoder;
#[cfg(test)]
pub(crate) mod replay;
pub use bridge::{Bridges, Method};
use encoder::Encoder;
use ndarray::Array1;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::OnceLock,
};

type Vector = Array1<f32>;
static MODEL: OnceLock<Model> = OnceLock::new();

pub fn start() {
    let Ok(dir) = std::env::var("MEMORY_MODEL_DIR") else {
        return;
    };
    if dir.is_empty() || MODEL.get().is_some() {
        return;
    }
    if let Some(model) = Model::load(Path::new(&dir)) {
        let _ = MODEL.set(model);
        println!("Local multilingual memory ready");
    } else {
        eprintln!("Local memory checkpoint unavailable or invalid; using sparse recall");
    }
}

// Each pair contrasts two plausible responses to a situation. Compare with
// both poles, and abstain if a sentence could fit either or several axes.
// The labels are hypotheses about interaction in this chat, never identities.
const POLES: &[(&str, [&str; 2])] = &[
    (
        "checking evidence before deciding",
        [
            "I need facts and proof before I decide.",
            "Please show me the sources and data supporting that claim.",
        ],
    ),
    (
        "relying on intuition",
        [
            "I trust my intuition and go with my gut.",
            "I decide by instinct, based on what feels right.",
        ],
    ),
    (
        "planning ahead",
        [
            "I like to plan everything in advance.",
            "I prefer a clear schedule with steps and deadlines.",
        ],
    ),
    (
        "improvising as things change",
        [
            "I prefer to improvise and see what happens.",
            "I like making it up as I go along.",
        ],
    ),
    (
        "thinking things through with others",
        [
            "I like making decisions together with other people.",
            "I prefer working in a team and discussing ideas together.",
        ],
    ),
    (
        "working things out independently",
        [
            "I prefer to work alone and decide for myself.",
            "I need time on my own to think this through.",
        ],
    ),
    (
        "valuing emotional support",
        [
            "I want someone to listen and understand how I feel.",
            "I need empathy and reassurance right now.",
        ],
    ),
    (
        "seeking practical solutions",
        [
            "I want practical advice on how to fix this problem.",
            "Please tell me what concrete action I can take to solve this.",
        ],
    ),
    (
        "wanting the main point quickly",
        [
            "I prefer short, direct answers.",
            "Please just give me the bottom line in one sentence.",
        ],
    ),
    (
        "wanting detailed explanations",
        [
            "I prefer a thorough, detailed explanation.",
            "Please walk me through the reasoning step by step.",
        ],
    ),
];

struct Model {
    encoder: Encoder,
    poles: Vec<Vector>,
}

impl Model {
    fn load(dir: &Path) -> Option<Self> {
        let encoder = Encoder::load(dir)?;
        let poles = POLES
            .iter()
            .flat_map(|(_, pair)| pair)
            .map(|s| encoder.embed(s))
            .collect::<Option<_>>()?;
        Some(Self { encoder, poles })
    }

    fn tendency(&self, text: &str, vector: &Vector) -> Option<usize> {
        let text = text
            .trim()
            .trim_start_matches('\u{fffc}')
            .trim()
            .to_lowercase();
        if text.len() > 320
            || text.contains(['"', '“', '”', '„', '>', '`', '\n', ':', '*'])
            || ![
                "i ",
                "i'd ",
                "i’m ",
                "please ",
                "could you ",
                "can you ",
                "potřebuji ",
                "potřebuju ",
                "chci ",
                "preferuji ",
                "raději ",
                "rád ",
                "ráda ",
                "prosím ",
                "mám rád",
                "ich ",
                "bitte ",
                "je ",
                "j’aime ",
                "prefiero ",
                "quiero ",
                "me gusta ",
            ]
            .iter()
            .any(|prefix| text.starts_with(prefix))
        {
            return None;
        }
        let negated = text.split_whitespace().any(|w| {
            matches!(
                w,
                "not"
                    | "never"
                    | "no"
                    | "don't"
                    | "don’t"
                    | "hate"
                    | "dislike"
                    | "used"
                    | "if"
                    | "pretend"
                    | "said"
                    | "say"
                    | "ne"
                    | "nechci"
                    | "nerad"
                    | "nerada"
                    | "nicht"
                    | "kein"
                    | "pas"
                    | "nunca"
            )
        });
        let mut scores: Vec<_> = self
            .poles
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .map(|(i, pair)| (i, vector.dot(&pair[0]).max(vector.dot(&pair[1]))))
            .collect();
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        let (pole, best) = scores[0];
        if best < 0.60 || best - scores[1].1 < 0.07 {
            return None;
        }
        // A negation can interrupt either direction, never prove the opposite.
        Some(if negated {
            POLES.len() + pole / 2
        } else {
            pole
        })
    }
}

struct Entry {
    vector: Vector,
    words: BTreeSet<u64>,
    at: i64,
    tendency: Option<usize>,
}

#[derive(Default)]
pub struct Index<I> {
    salt: std::hash::RandomState,
    pending: BTreeSet<I>,
    docs: BTreeMap<I, Entry>,
    // Each source nominates its three nearest neighbours above the floor.
    // A reverse index makes the union undirected, including after displacement.
    best: BTreeMap<I, Vec<(I, f32)>>,
    reverse: BTreeMap<I, BTreeSet<I>>,
}

pub struct Pattern<I> {
    pub label: &'static str,
    pub sources: [I; 2],
}

fn nominate<I: Ord + Copy>(list: &mut Vec<(I, f32)>, id: I, similarity: f32) -> Option<I> {
    list.push((id, similarity));
    list.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    if list.len() > 3 {
        list.pop().map(|p| p.0)
    } else {
        None
    }
}

impl<I: Copy + Ord> Index<I> {
    pub fn enqueue(&mut self, id: I) {
        if MODEL.get().is_some() && !self.docs.contains_key(&id) {
            self.pending.insert(id);
        }
    }

    pub fn next(&mut self) -> Option<I> {
        self.pending.pop_last()
    }

    pub fn busy(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn similarity(&self, a: I, b: I) -> Option<f32> {
        Some(self.docs.get(&a)?.vector.dot(&self.docs.get(&b)?.vector))
    }

    /// Mean cosine of distinct local originals, including pairs too weak
    /// to be neighbours. For unit vectors ||sum||² = n + 2 sum_{i<j} cos(i,j).
    /// Recompute from eligible sources only. Neither the sum nor a direction
    /// leaves this index; a rotation of every local vector has no effect.
    pub fn cohesion(&self, eligible: impl Fn(I) -> bool) -> f32 {
        let mut vectors = self
            .docs
            .iter()
            .filter_map(|(&id, d)| eligible(id).then_some(&d.vector));
        let (Some(first), Some(second)) = (vectors.next(), vectors.next()) else {
            return 0.;
        };
        let mut sum = first + second;
        let mut count = 2usize;
        for vector in vectors {
            sum += vector;
            count += 1;
        }
        let n = count as f32;
        ((sum.dot(&sum) - n) / (n * (n - 1.))).clamp(0., 1.)
    }

    pub fn strength(&self, a: I, b: I) -> f64 {
        [(a, b), (b, a)]
            .into_iter()
            .find_map(|(id, other)| {
                self.best
                    .get(&id)?
                    .iter()
                    .find(|p| p.0 == other)
                    .map(|p| f64::from(p.1))
            })
            .unwrap_or(0.)
    }

    pub fn observe(&mut self, id: I, at: i64, text: &str, personal: bool) -> bool {
        let Some(model) = MODEL.get() else {
            return false;
        };
        let Some(vector) = model.encoder.embed(text) else {
            return false;
        };
        let tendency = if personal {
            model.tendency(text, &vector)
        } else {
            None
        };
        self.insert(
            id,
            Entry {
                vector,
                words: bridge::words(&self.salt, text),
                at,
                tendency,
            },
        )
    }

    fn insert(&mut self, id: I, entry: Entry) -> bool {
        if self.docs.contains_key(&id) {
            return false;
        }
        let mut best = Vec::new();
        for (&other, doc) in &self.docs {
            let similarity = entry.vector.dot(&doc.vector);
            if similarity < 0.64 {
                continue;
            }
            nominate(&mut best, other, similarity);
            let old = nominate(self.best.entry(other).or_default(), id, similarity);
            if old != Some(id) {
                if let Some(former) = old {
                    self.reverse.get_mut(&former).unwrap().remove(&other);
                }
                self.reverse.entry(id).or_default().insert(other);
            }
        }
        for &(other, _) in &best {
            self.reverse.entry(other).or_default().insert(id);
        }
        self.best.insert(id, best);
        self.docs.insert(id, entry);
        // Even a source below the neighbour floor changes local cohesion.
        self.docs.len() > 1
    }

    pub fn remove(&mut self, id: I) {
        self.pending.remove(&id);
        self.docs.remove(&id);
        for (other, _) in self.best.remove(&id).unwrap_or_default() {
            self.reverse.get_mut(&other).unwrap().remove(&id);
        }
        // Refill displaced neighbours only where this source held a slot.
        for n in self.reverse.remove(&id).unwrap_or_default() {
            let mut best = Vec::new();
            for (&other, doc) in &self.docs {
                if other == n {
                    continue;
                }
                let similarity = self.docs[&n].vector.dot(&doc.vector);
                if similarity >= 0.64 {
                    nominate(&mut best, other, similarity);
                }
            }
            for &(other, _) in &best {
                self.reverse.entry(other).or_default().insert(n);
            }
            self.best.insert(n, best);
        }
    }

    pub fn links(&self, id: I) -> impl Iterator<Item = (I, f64)> + '_ {
        let direct = self.best.get(&id).map(Vec::as_slice).unwrap_or_default();
        direct
            .iter()
            .copied()
            .chain(
                self.reverse
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter_map(move |&other| {
                        if direct.iter().any(|p| p.0 == other) {
                            return None;
                        }
                        self.best[&other]
                            .iter()
                            .find(|p| p.0 == id)
                            .map(|p| (other, p.1))
                    }),
            )
            .map(|(other, sim)| (other, f64::from(sim)))
    }

    pub fn rank(&self, text: &str, eligible: impl Fn(I) -> bool) -> Vec<I> {
        if self.docs.is_empty() {
            return vec![];
        }
        let Some(q) = MODEL.get().and_then(|m| m.encoder.embed(text)) else {
            return vec![];
        };
        let mut hits: Vec<_> = self
            .docs
            .iter()
            .filter(|(id, _)| eligible(**id))
            .map(|(&id, doc)| (id, q.dot(&doc.vector)))
            .filter(|p| p.1 >= 0.42)
            .collect();
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
        // A semantic page represents a topic by its best matching original.
        // Keep paraphrases available after distinct evidence, not as votes.
        let mut pick = Vec::new();
        let mut repeats = Vec::new();
        for (id, _) in hits.into_iter().take(48) {
            if pick
                .iter()
                .any(|&n| self.similarity(n, id).is_some_and(|s| s > 0.90))
            {
                repeats.push(id);
            } else {
                pick.push(id);
            }
            if pick.len() >= 12 {
                break;
            }
        }
        pick.extend(repeats);
        pick
    }

    /// Only compare one verified author's own eligible observations. Merge
    /// close paraphrases and bursts. A later contrary example suspends an
    /// inference until two new independent occasions support a direction.
    pub fn patterns(&self, now: i64, eligible: impl Fn(I) -> bool) -> Vec<Pattern<I>> {
        let mut evidence: Vec<_> = self
            .docs
            .iter()
            .filter_map(|(&id, d)| {
                let pole = d.tendency?;
                let age = now.saturating_sub(d.at);
                ((0..=90 * 86_400_000).contains(&age) && eligible(id)).then_some((d.at, id, pole))
            })
            .collect();
        evidence.sort_unstable_by(|a, b| b.cmp(a));
        let mut patterns = Vec::new();
        let mut seen = BTreeSet::new();
        for (pos, &(at, id, pole)) in evidence.iter().enumerate() {
            let axis = |p| {
                if p >= POLES.len() {
                    p - POLES.len()
                } else {
                    p / 2
                }
            };
            if !seen.insert(axis(pole)) || pole >= POLES.len() {
                continue;
            }
            for &(t, old, p) in &evidence[pos + 1..] {
                if axis(p) != axis(pole) {
                    continue;
                }
                if pole != p {
                    break;
                }
                if at.saturating_sub(t) < 1_800_000
                    || self.docs[&id].vector.dot(&self.docs[&old].vector) >= 0.92
                {
                    continue;
                }
                patterns.push(Pattern {
                    label: POLES[pole].0,
                    sources: [old, id],
                });
                break;
            }
            if patterns.len() == 2 {
                break;
            }
        }
        patterns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cohesion_is_local_orientation_free_and_rebuilt_from_survivors() {
        let mut index = Index::default();
        for (id, (x, y)) in [(1., 0.), (0., 1.), (0.6, 0.8)].into_iter().enumerate() {
            index.insert(
                id,
                Entry {
                    vector: Array1::from(vec![x, y]),
                    words: Default::default(),
                    at: 0,
                    tendency: None,
                },
            );
        }
        assert_eq!(index.cohesion(|i| i == 2), 0.);
        assert_eq!(index.cohesion(|i| i != 2), 0.);
        assert!((index.cohesion(|_| true) - 1.4 / 3.).abs() < 1e-6);
        assert_eq!(index.strength(0, 2), 0.);
        let expected = index.cohesion(|i| i != 1);
        assert!((expected - 0.6).abs() < 1e-6);
        for doc in index.docs.values_mut() {
            doc.vector.swap(0, 1);
        }
        index.remove(1);
        assert_eq!(index.cohesion(|_| true), expected);
    }

    #[test]
    fn withdrawal_matches_a_clean_rebuild_in_both_directions() {
        let build = |skip| {
            let mut index = Index::default();
            for id in (1..=8).rev().filter(|&id| id != skip) {
                let angle = id as f32 * 0.08;
                let vector = Array1::from(vec![angle.cos(), angle.sin()]);
                index.insert(
                    id,
                    Entry {
                        vector,
                        words: Default::default(),
                        at: id,
                        tendency: None,
                    },
                );
            }
            index
        };
        let mut index = build(0);
        index.remove(4);
        let clean = build(4);
        for id in 1..=8 {
            let links = |index: &Index<i64>| index.links(id).collect::<BTreeMap<_, _>>();
            assert_eq!(links(&index), links(&clean));
            for (other, score) in links(&index) {
                assert_eq!(index.strength(other, id), score);
                assert_eq!(index.strength(id, other), score);
            }
        }
    }

    #[test]
    #[ignore = "requires pinned local MEMORY_MODEL_DIR"]
    fn multilingual_consolidation() {
        start();
        let m = MODEL.get().expect("pinned checkpoint");
        let mut index = Index::default();
        let t = std::time::Instant::now();
        for (i, text) in [
            "I prefer a short answer without extra details.",
            "Please get straight to the point in a sentence.",
            "Můj pes se ztratil v lese.",
            "The airport is closed for repairs.",
            "My dog got lost in the woods.",
        ]
        .into_iter()
        .enumerate()
        {
            index.observe(i, i as i64 * 3_600_000, text, true);
        }
        assert_eq!(
            index
                .rank("My puppy disappeared among the trees", |i| i != 4)
                .first(),
            Some(&2)
        );
        assert!(index.links(4).any(|p| p.0 == 2));
        let profiles = index.patterns(20_000_000, |_| true);
        assert!(profiles
            .iter()
            .any(|p| p.sources == [0, 1] && p.label == POLES[8].0));
        assert!(index.patterns(20_000_000, |i| i != 0).is_empty());
        index.observe(
            5,
            19_000_000,
            "I prefer detailed explanations with all the reasoning.",
            true,
        );
        assert!(index.patterns(20_000_000, |_| true).is_empty());
        index.remove(5);
        index.remove(0);
        assert!(index.patterns(20_000_000, |_| true).is_empty());
        assert!(m.encoder.embed("").is_none());
        eprintln!("Six sources plus one query: {:?}", t.elapsed());
    }
}
