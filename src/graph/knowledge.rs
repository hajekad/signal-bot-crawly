//! Disposable per-chat observations. Keep only salted feature IDs, source
//! offsets and typed relations. No plaintext fact store or serialized vectors.
use super::{identity, retention, Graph};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    hash::{BuildHasher, RandomState},
    ops::Range,
};

pub(super) const FAN: usize = 16;
const SAMPLES: usize = 4;

#[derive(Default)]
pub(super) struct Index {
    pub semantic: crate::semantic::Index<usize>,
    pub bridges: crate::semantic::Bridges<usize>,
    pub docs: BTreeMap<usize, Features>,
    pub length: usize,
    pub claims: BTreeMap<usize, Vec<Claim>>,
    /// Two-way index into the very same version chains used by reflect.
    /// The third value is the actual later source, not max(message id):
    /// effective dates can arrive out of order.
    pub relations: BTreeMap<(usize, usize), (&'static str, f64, usize)>,
    // Each level summarizes FAN children by representative original IDs.
    pages: BTreeMap<(u8, usize), Vec<usize>>,
    dirty: BTreeSet<(u8, usize)>,
}

pub(super) struct Features {
    pub terms: BTreeMap<u64, u16>,
    pub length: usize,
}

impl Features {
    pub fn new(text: &str, hash: &RandomState) -> Self {
        let mut terms = BTreeMap::new();
        let mut length = 0;
        for word in text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 3)
        {
            let count = terms
                .entry(hash.hash_one(word.to_lowercase()))
                .or_insert(0_u16);
            *count = count.saturating_add(1);
            length += 1;
        }
        Self { terms, length }
    }
}

impl Index {
    pub fn retain(&mut self, id: usize, text: &str, hash: &RandomState) {
        let features = Features::new(text, hash);
        self.length += features.length;
        self.docs.insert(id, features);
        self.dirty_page(id);
    }

    pub fn withdraw(&mut self, id: usize) {
        self.bridges = Default::default();
        self.semantic.remove(id);
        self.claims.clear();
        self.relations.clear();
        if let Some(old) = self.docs.remove(&id) {
            self.length -= old.length;
            self.dirty_page(id);
        }
    }

    pub(super) fn dirty_page(&mut self, id: usize) {
        let mut index = (id - 1) / FAN;
        // Include previously cached ancestors even if the last page shrank.
        for level in 1..=usize::BITS as u8 / 4 {
            self.pages.remove(&(level, index));
            self.dirty.insert((level, index));
            index /= FAN;
            if index == 0 && level >= self.depth() && !self.pages.contains_key(&(level + 1, 0)) {
                break;
            }
        }
    }

    pub fn depth(&self) -> u8 {
        let last = self.docs.last_key_value().map_or(1, |(&id, _)| id);
        ((usize::BITS - (last - 1).leading_zeros()).div_ceil(4) as u8).max(1)
    }

    /// Select diverse representative messages, not a summary of a summary.
    /// Always keep endpoints; prefer the most additional distinct terms.
    pub(super) fn representatives(&self, mut ids: Vec<usize>) -> Vec<usize> {
        if ids.len() <= SAMPLES {
            return ids;
        }
        let mut chosen = vec![ids.remove(0), ids.pop().unwrap()];
        let mut seen = HashSet::new();
        for id in &chosen {
            seen.extend(self.docs[id].terms.keys().copied());
        }
        while chosen.len() < SAMPLES {
            let Some((pos, _)) = ids.iter().enumerate().max_by_key(|(_, id)| {
                let fresh = self.docs[id]
                    .terms
                    .keys()
                    .filter(|k| !seen.contains(*k))
                    .count();
                // Prefer a new meaning over a paraphrase of an endpoint.
                let similarity = chosen
                    .iter()
                    .filter_map(|&n| self.semantic.similarity(**id, n))
                    .fold(0.0, f32::max);
                ((fresh as f32 + 1.) * (1. - similarity).clamp(0.02, 1.) * 100.) as usize
            }) else {
                break;
            };
            let id = ids.remove(pos);
            seen.extend(self.docs[&id].terms.keys().copied());
            chosen.push(id);
        }
        chosen.sort_unstable();
        chosen
    }

    pub fn children(&self, level: u8, page: usize) -> Vec<usize> {
        // Sparse archives can have large gaps after expiry or forget.
        let Some(span) = FAN.checked_pow(u32::from(level.saturating_sub(1))) else {
            return vec![];
        };
        let Some(base) = page.checked_mul(FAN).and_then(|v| v.checked_mul(span)) else {
            return vec![];
        };
        (0..FAN)
            .filter_map(|i| {
                let from = base.checked_add(i.checked_mul(span)?)?.checked_add(1)?;
                let to = from.saturating_add(span - 1);
                self.docs.range(from..=to).next().map(|_| (from - 1) / span)
            })
            .collect()
    }

    pub fn samples(&self, level: u8, page: usize) -> Vec<usize> {
        if level == 0 {
            return vec![page + 1];
        }
        if let Some(ids) = self.pages.get(&(level, page)) {
            return ids.clone();
        }
        let ids = self
            .children(level, page)
            .into_iter()
            .flat_map(|child| self.samples(level - 1, child))
            .collect();
        self.representatives(ids)
    }

    pub fn reflect(&mut self, budget: usize) {
        // Lower levels first. When a new root grows, the previous root is
        // still the complete summary of its own range.
        for _ in 0..budget {
            let Some((level, page)) = self.dirty.pop_first() else {
                break;
            };
            let samples = self.samples(level, page);
            if !samples.is_empty() {
                self.pages.insert((level, page), samples);
            }
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    World,
    Experience,
    View,
    Plan,
    Request,
    Decision,
    Question,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Change {
    #[default]
    State,
    Replace,
    End,
}

/// No model-selected account IDs. Direction is derived from the source
/// envelope; "parent" means its resolved, exact Signal reply parent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposed {
    source: usize,
    kind: Kind,
    about: String,
    facet: String,
    quote: String,
    #[serde(default)]
    change: Change,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    until: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug)]
enum About {
    Speaker,
    World,
    Parent,
    Tag(usize),
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub(super) struct Claim {
    // No mixed transient/inferred batch can hitchhike on a later save of
    // another annotation of the same original.
    #[serde(skip)]
    durable: bool,
    about: About,
    /// Local p numbers can be renumbered after deletion/restart.
    #[serde(skip)]
    pub subject: Option<usize>,
    pub kind: Kind,
    pub facet: String,
    pub range: Range<usize>,
    pub change: Change,
    pub from: i64,
    pub until: Option<i64>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Perspective<'a> {
    pub observer: usize,
    pub subject: Option<usize>,
    pub kind: Kind,
    pub facet: &'a str,
    pub previous: bool,
    pub character: Option<&'a str>,
    generation: Option<usize>,
}

type Chains<'a> = BTreeMap<Perspective<'a>, Vec<(usize, &'a Claim)>>;

impl Graph {
    pub(super) fn chains(&self, known: i64) -> Chains<'_> {
        let mut chains = Chains::new();
        for (&id, claims) in &self.knowledge.claims {
            if !self.live(id) || self.nodes[&id].timestamp > known {
                continue;
            }
            let Some(observer) = self.author(id) else {
                continue;
            };
            for c in claims {
                let key = Perspective {
                    observer,
                    subject: c.subject,
                    kind: c.kind,
                    facet: &c.facet,
                    previous: observer == 0 && self.historical(id),
                    generation: self.nodes[&id].voice_generation,
                    character: self.nodes[&id].character.as_deref(),
                };
                chains.entry(key).or_default().push((id, c));
            }
        }
        for chain in chains.values_mut() {
            chain.sort_by_key(|(id, c)| (c.from, self.nodes[id].timestamp, *id));
        }
        chains
    }

    /// One predecessor per version, not a clique of everyone who ever
    /// mentioned the subject. Different observers are never superseded.
    pub(super) fn reconcile(&mut self) {
        let mut relations = BTreeMap::new();
        let mut views = BTreeMap::new();
        for (perspective, chain) in self.chains(i64::MAX) {
            for window in chain.windows(2) {
                let (older, _) = window[0];
                let (newer, c) = window[1];
                if older == newer {
                    continue;
                }
                let edge = match c.change {
                    Change::Replace => ("revises", 2., newer),
                    Change::End => ("withdraws", 2., newer),
                    Change::State => ("same_facet", 1., newer),
                };
                for pair in [(older, newer), (newer, older)] {
                    relations.insert(pair, edge);
                }
            }
            if let Some(&(id, _)) = chain.last() {
                views
                    .entry((perspective.subject, perspective.kind, perspective.facet))
                    .or_insert_with(Vec::new)
                    .push((id, perspective.observer));
            }
        }
        for group in views.values_mut() {
            group.sort_unstable();
            for window in group.windows(2) {
                let [(a, p), (b, q)] = window else {
                    continue;
                };
                if p != q {
                    for pair in [(*a, *b), (*b, *a)] {
                        relations.entry(pair).or_insert(("also_about", 0.75, *b));
                    }
                }
            }
        }
        if self.knowledge.relations != relations {
            self.knowledge.relations = relations;
            self.projection_revision += 1;
        }
    }
    pub fn live(&self, id: usize) -> bool {
        self.visible(id)
            && self
                .nodes
                .get(&id)
                .is_some_and(|m| retention::deadline(m) > retention::now())
    }

    pub(super) fn peer(&self, who: &str) -> Option<usize> {
        if who == crate::bot_identity().0 {
            Some(0)
        } else {
            self.people.get(who).copied()
        }
    }

    pub(super) fn author(&self, id: usize) -> Option<usize> {
        self.peer(identity(self.nodes.get(&id)?))
    }

    pub(super) fn observe(
        &mut self,
        value: &serde_json::Value,
        allowed: &BTreeSet<usize>,
        durable: bool,
    ) -> BTreeSet<usize> {
        let mut changed = BTreeSet::new();
        for row in value["claims"].as_array().into_iter().flatten().take(128) {
            let Ok(p) = serde_json::from_value::<Proposed>(row.clone()) else {
                continue;
            };
            if !allowed.contains(&p.source)
                || p.quote.trim().is_empty()
                || p.quote.len() > 640
                || p.facet.trim().is_empty()
                || p.facet.len() > 96
                || self
                    .knowledge
                    .claims
                    .get(&p.source)
                    .is_some_and(|rows| rows.len() >= 6)
            {
                continue;
            }
            let Some(mut claim) = self.validate(&p) else {
                continue;
            };
            claim.durable = durable;
            let rows = self.knowledge.claims.entry(p.source).or_default();
            if !rows
                .iter()
                .any(|c| c.range == claim.range && c.facet == claim.facet)
            {
                rows.push(claim);
                changed.insert(p.source);
            }
        }
        changed
    }

    fn bind(&self, source: usize, about: About) -> Option<Option<usize>> {
        Some(match about {
            About::Speaker => Some(self.author(source)?),
            About::World => None,
            About::Parent => Some(self.author(self.parent(source).filter(|n| self.live(*n))?)?),
            About::Tag(i) => Some(self.peer(&self.nodes[&source].mentions.get(i)?.uuid)?),
        })
    }

    fn validate(&self, p: &Proposed) -> Option<Claim> {
        let mut m = self.message(p.source);
        m.reactions.clear();
        if m.has_visual_media() {
            m.restrict_to_original()?;
        }
        // A separate agent reporting back isn't the account's own view.
        if m.voice_generation == Some(0) {
            return None;
        }
        let mut spans = Vec::new();
        let text = crate::render_text(&m, |_, range| spans.push(range));
        let mut matches = text.match_indices(&p.quote);
        let start = matches.next()?.0;
        if matches.next().is_some() {
            return None;
        }
        let end = start + p.quote.len();
        let about = match p.about.as_str() {
            "self" => About::Speaker,
            "world" => About::World,
            "parent" => About::Parent,
            tag => {
                let i = tag
                    .strip_prefix("tag")?
                    .parse::<usize>()
                    .ok()?
                    .checked_sub(1)?;
                let mention = m.mentions.get(i)?;
                let label = if mention.uuid == crate::bot_identity().0 {
                    &crate::bot_identity().1
                } else {
                    &mention.name
                };
                let span = spans.get(i)?;
                if label.is_empty()
                    || crate::is_identifier(label)
                    || span.start < start
                    || span.end > end
                    || spans.len() != m.mentions.len()
                    || text.get(span.end..)?.starts_with(char::is_alphanumeric)
                {
                    return None;
                }
                About::Tag(i)
            }
        };
        let subject = self.bind(p.source, about)?;
        // Do not turn "I do not like tea" into "like tea". Include the
        // containing sentence or drop the hint if it cannot be shown safely.
        let boundary = ['\n', '.', '?', '!', '。', '？', '！'];
        let left = text[..start]
            .rmatch_indices(boundary)
            .next()
            .map_or(0, |(i, s)| i + s.len());
        let right = if p.quote.ends_with(boundary) {
            end
        } else {
            text[end..]
                .match_indices(boundary)
                .next()
                .map_or(text.len(), |(i, s)| end + i + s.len())
        };
        if right - left > 800 {
            return None;
        }
        // A date is optional. Reject invented dates instead of manufacturing
        // validity from a deadline, another message or a relative expression.
        let day = |s: &str| {
            p.quote
                .contains(s)
                .then(|| crate::scheduler::iso_day_ms(s))
                .flatten()
        };
        let from = match p.from.as_deref() {
            Some(s) => day(s)?,
            None => m.timestamp,
        };
        let until = match p.until.as_deref() {
            Some(s) => Some(day(s)?),
            None => None,
        };
        if until.is_some_and(|end| end <= from) {
            return None;
        }
        if matches!(p.kind, Kind::Plan | Kind::Question | Kind::Request)
            && (p.from.is_some() || p.until.is_some())
        {
            return None;
        }
        let key = p.facet.trim().to_lowercase();
        let facet = self.policy.annotation_key.as_deref().map_or_else(
            || self.hash.hash_one(&key).to_string(),
            |secret| crate::crypto::derive(secret, format!("facet:{key}").as_bytes()),
        );
        Some(Claim {
            durable: false,
            about,
            subject,
            kind: p.kind,
            facet,
            range: left..right,
            change: p.change,
            from,
            until,
        })
    }

    /// The archive contains no inferred prose or durable local speaker IDs.
    /// Offsets are meaningful only with this exact rendering of the original.
    pub(super) fn checkpoint_claims(&self, id: usize) {
        // A reaction may also trigger a rewrite. In-memory-only rows
        // must never be promoted into the vault as a side effect.
        if self.volatile.contains_key(&id) || self.nodes[&id].ttl != Some(0) {
            return;
        }
        let (Some(key), Some(files)) = (&self.policy.annotation_key, &self.files) else {
            return;
        };
        let stamp = crate::crypto::derive(key, self.evidence(id).as_bytes());
        let durable: Vec<_> = self.knowledge.claims[&id]
            .iter()
            .filter(|c| c.durable)
            .collect();
        if durable.is_empty() {
            return;
        }
        let data = zeroize::Zeroizing::new(serde_json::to_vec(&(stamp, durable)).unwrap());
        files.annotate(id, &self.message(id), key, &data);
    }

    pub(super) fn restore_claims(&mut self, id: usize, data: &[u8]) {
        if !self.live(id) || self.nodes[&id].ttl != Some(0) {
            return;
        }
        let Some(key) = &self.policy.annotation_key else {
            return;
        };
        let Ok((stamp, mut claims)) = serde_json::from_slice::<(String, Vec<Claim>)>(data) else {
            return;
        };
        let text = self.evidence(id);
        if crate::crypto::derive(key, text.as_bytes()) != stamp {
            return;
        }
        claims.retain_mut(|c| {
            let Some(subject) = self.bind(id, c.about) else {
                return false;
            };
            c.subject = subject;
            c.durable = true;
            text.get(c.range.clone()).is_some()
        });
        if !claims.is_empty() {
            self.knowledge.claims.insert(id, claims);
        }
    }

    pub(super) fn evidence(&self, id: usize) -> String {
        let mut message = self.message(id);
        message.reactions.clear();
        if message.has_visual_media() && message.restrict_to_original().is_none() {
            return String::new();
        }
        crate::display_text(&message)
    }
}
