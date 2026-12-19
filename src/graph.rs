//! Chat-local Signal graph. Only Signal can set quote edges. Salience and
//! model-derived links are advisory and cannot affect delivery or authorship.
use crate::{
    bot_identity, display_text,
    memory::ChatMessage,
    person_name, sender_label,
    signal::{Message, Quote},
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet},
};

fn terms(s: &str) -> BTreeSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect()
}

#[derive(Default)]
pub struct Archive {
    pub chats: HashMap<String, Graph>,
    count: usize,
    last_trim: usize,
}

#[derive(Default)]
pub struct Graph {
    // IDs grow in arrival order, even when a phone's clock runs behind.
    next: usize,
    pub nodes: BTreeMap<usize, Message>,
    times: HashMap<i64, Vec<usize>>,
    replies: HashMap<i64, Vec<usize>>,
    people: HashMap<String, usize>,
    words: HashMap<String, Vec<usize>>,
    concepts: HashMap<String, Vec<usize>>,
    // Direction and kind are preserved. Only distance treats links as symmetric.
    links: BTreeMap<(usize, usize), (&'static str, f64)>,
}

fn identity(m: &Message) -> &str {
    m.sender_uuid.as_deref().unwrap_or(&m.sender)
}

impl Archive {
    pub fn graph(&mut self, chat: &str) -> &mut Graph {
        self.chats.entry(chat.into()).or_default()
    }
    pub fn forget(&mut self, chat: &str) {
        if let Some(g) = self.chats.remove(chat) {
            self.count -= g.nodes.len();
        }
    }
    pub fn insert(&mut self, chat: &str, m: Message) {
        let graph = self.graph(chat);
        let n = graph.people.len() + 1;
        graph.people.entry(identity(&m).into()).or_insert(n);
        let id = if let Some(id) = graph.id(&m) {
            // Attachment processing can enrich a previously indexed caption.
            let old = &graph.nodes[&id];
            if old.text == m.text && old.quote == m.quote {
                graph.nodes.insert(id, m);
                return;
            }
            for word in terms(&old.text) {
                if let Some(ids) = graph.words.get_mut(&word) {
                    ids.retain(|n| *n != id);
                }
            }
            if let Some(ids) = old
                .quote
                .as_ref()
                .and_then(|q| graph.replies.get_mut(&q.id))
            {
                ids.retain(|n| *n != id);
            }
            for ids in graph.concepts.values_mut() {
                ids.retain(|n| *n != id);
            }
            graph.links.retain(|(a, b), _| *a != id && *b != id);
            id
        } else {
            graph.next += 1;
            graph.times.entry(m.timestamp).or_default().push(graph.next);
            graph.next
        };
        // Only index a message once, not once per prompt or tool round.
        for (other, strength) in graph.matches(&m.text, id) {
            graph.link(id, other, ("related_to", strength));
        }
        for word in terms(&m.text) {
            graph.words.entry(word).or_default().push(id);
        }
        if let Some(q) = &m.quote {
            graph.replies.entry(q.id).or_default().push(id);
        }
        if graph.nodes.insert(id, m).is_none() {
            self.count += 1;
        }
    }
    pub fn get_mut(&mut self, chat: &str, ms: i64) -> Option<&mut Message> {
        let graph = self.chats.get_mut(chat)?;
        let [id] = graph.times.get(&ms)?.as_slice() else {
            return None;
        };
        graph.nodes.get_mut(id)
    }
    pub fn resolve(&self, chat: &str, q: &Quote) -> Option<&Message> {
        let g = self.chats.get(chat)?;
        g.nodes.get(&g.resolve(q)?)
    }
    pub fn chain<'a>(
        &'a self,
        chat: &str,
        first: &'a Quote,
    ) -> (Vec<&'a Message>, Option<&'a Quote>) {
        let Some(g) = self.chats.get(chat) else {
            return (vec![], Some(first));
        };
        let (path, missing) = g.path(first);
        (path.iter().map(|id| &g.nodes[id]).collect(), missing)
    }
    // Trim whole disconnected components, not arbitrary segments of a live thread.
    pub fn trim(&mut self) {
        if self.count <= 12000 || self.count < self.last_trim + 2000 {
            return;
        }
        let mut keys: Vec<_> = self
            .chats
            .iter()
            .flat_map(|(chat, g)| {
                g.nodes
                    .iter()
                    .map(move |(&id, m)| (m.timestamp, chat.as_str(), id))
            })
            .collect();
        keys.sort_unstable();
        let mut keep: HashMap<String, HashSet<usize>> = HashMap::new();
        for (_, chat, id) in keys.into_iter().rev().take(10000) {
            keep.entry(chat.to_owned()).or_default().insert(id);
        }
        self.count = 0;
        for (chat, g) in &mut self.chats {
            // A compact transcript may still reference an evicted ID.
            let ids = keep.entry(chat.clone()).or_default();
            let mut work: Vec<_> = ids.iter().copied().collect();
            while let Some(id) = work.pop() {
                for n in g.parent(id).into_iter().chain(g.children(id)) {
                    if ids.insert(n) {
                        work.push(n);
                    }
                }
            }
            g.nodes.retain(|id, _| ids.contains(id));
            let prune = |bucket: &mut Vec<usize>| {
                bucket.retain(|id| ids.contains(id));
                !bucket.is_empty()
            };
            g.times.retain(|_, bucket| prune(bucket));
            g.replies.retain(|_, bucket| prune(bucket));
            g.words.retain(|_, bucket| prune(bucket));
            g.concepts.retain(|_, bucket| prune(bucket));
            g.links
                .retain(|(a, b), _| ids.contains(a) && ids.contains(b));
            self.count += g.nodes.len();
        }
        self.last_trim = self.count;
    }
}

impl Graph {
    fn link(&mut self, a: usize, b: usize, edge: (&'static str, f64)) {
        // Index both directions for local walks; the larger ID is the source.
        self.links.insert((a, b), edge);
        self.links.insert((b, a), edge);
    }

    pub fn id(&self, m: &Message) -> Option<usize> {
        self.times
            .get(&m.timestamp)?
            .iter()
            .copied()
            .find(|id| identity(&self.nodes[id]) == identity(m))
    }
    pub fn resolve(&self, q: &Quote) -> Option<usize> {
        if q.id == 0 {
            return None;
        }
        let ids = self.times.get(&q.id)?;
        ids.iter()
            .copied()
            .find(|id| {
                let m = &self.nodes[id];
                m.sender == q.author || identity(m) == q.author
            })
            .or_else(|| (q.author == "unknown" && ids.len() == 1).then(|| ids[0]))
    }
    pub fn parent(&self, id: usize) -> Option<usize> {
        self.resolve(self.nodes.get(&id)?.quote.as_ref()?)
    }
    pub fn children(&self, id: usize) -> impl Iterator<Item = usize> + '_ {
        self.replies
            .get(&self.nodes[&id].timestamp)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |child| self.parent(*child) == Some(id))
    }
    pub fn path<'a>(&'a self, first: &'a Quote) -> (Vec<usize>, Option<&'a Quote>) {
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut next = Some(first);
        while let Some(q) = next {
            let Some(id) = self.resolve(q) else { break };
            if !seen.insert(id) {
                next = None;
                break;
            }
            path.push(id);
            next = self.nodes[&id].quote.as_ref();
        }
        path.reverse();
        (path, next)
    }
    fn person(&self, id: &str, name: &str) -> String {
        if id == bot_identity().0 {
            return format!("you ({})", bot_identity().1);
        }
        self.people
            .get(id)
            .map_or_else(|| name.into(), |n| format!("{name} (p{n})"))
    }
    pub fn header(&self, m: &Message) -> String {
        let label = self.id(m).map(|id| format!("M{id} ")).unwrap_or_default();
        let mut header = format!(
            "{label}{} at {}",
            self.person(identity(m), sender_label(m)),
            m.timestamp
        );
        if let Some(q) = &m.quote {
            if let Some(id) = self.resolve(q) {
                let p = &self.nodes[&id];
                header.push_str(&format!(
                    " replying to {} at {} M{id}",
                    self.person(identity(p), sender_label(p)),
                    q.id
                ));
            } else {
                let who = self.person(&q.author, person_name(Some(&q.author)));
                header.push_str(&format!(
                    " replying to {who} at {} (only embedded quote available: {:?})",
                    q.id,
                    q.text.replace('\u{FFFC}', "@someone")
                ));
            }
        }
        if !m.mentions.is_empty() {
            let tags = m
                .mentions
                .iter()
                .map(|t| self.person(&t.uuid, person_name(Some(&t.name))))
                .collect::<Vec<_>>();
            header.push_str(&format!(" tagging {}", tags.join(", ")));
        }
        format!("[Signal: {header}]")
    }
    pub fn line(&self, m: &Message) -> String {
        format!("{} {}", self.header(m), display_text(m))
    }
    pub fn append(&self, log: &mut Vec<ChatMessage>, m: &Message, own: bool) {
        // Metadata stays on the input side: assistant examples are always plain speech.
        let mut row = if own {
            log.push(ChatMessage::new(
                "user",
                &format!("{} Delivered reply follows.", self.header(m)),
            ));
            ChatMessage::new("assistant", &display_text(m))
        } else {
            ChatMessage::new("user", &self.line(m))
        };
        row.node = self.id(m);
        log.push(row);
    }

    // Only the compacted slice can contribute annotations. Never accept invented
    // IDs, cross-chat references, arbitrary edge kinds or replacement quote links.
    pub fn absorb(&mut self, raw: &str, turns: &[ChatMessage]) -> String {
        let text = raw
            .trim()
            .trim_start_matches("```json")
            .trim_matches('`')
            .trim();
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return raw.trim().to_owned();
        };
        let Some(summary) = value["summary"].as_str().filter(|s| !s.trim().is_empty()) else {
            return String::new();
        };
        let allowed: HashSet<_> = turns
            .iter()
            .filter_map(|m| m.node)
            .filter(|n| self.nodes.contains_key(n))
            .collect();
        let id = |v: &serde_json::Value| {
            v.as_u64()
                .map(|v| v as usize)
                .filter(|n| allowed.contains(n))
        };
        for row in value["topics"].as_array().into_iter().flatten() {
            if let (Some(n), Some(topic)) = (id(&row[0]), row[1].as_str()) {
                for word in terms(topic) {
                    let ids = self.concepts.entry(word).or_default();
                    if !ids.contains(&n) {
                        ids.push(n);
                    }
                }
            }
        }
        for row in value["links"].as_array().into_iter().flatten() {
            let (Some(a), Some(b)) = (id(&row[0]), id(&row[2])) else {
                continue;
            };
            if a <= b {
                continue;
            }
            let edge = match row[1].as_str() {
                Some("continues") => ("continues", 1.5),
                Some("contradicts") => ("contradicts", 2.),
                Some("supersedes") => ("supersedes", 2.),
                Some("related_to") => ("related_to", 1.),
                _ => continue,
            };
            self.link(a, b, edge);
        }
        summary.trim().into()
    }

    // Claude-loops: rare shared anchors (wiki-edges), lexical and concept
    // rankings fused with salience-daemon's RRF. Only this chat is a corpus.
    fn matches(&self, query: &str, before: usize) -> Vec<(usize, f64)> {
        let wanted = terms(query);
        let mut scores = BTreeMap::<usize, f64>::new();
        for hits in [&self.words, &self.concepts] {
            let mut rank = BTreeMap::<usize, f64>::new();
            for ids in wanted
                .iter()
                .filter_map(|word| hits.get(word))
                .filter(|ids| !ids.is_empty())
            {
                let df = ids.len() as f64;
                let weight = ((self.nodes.len() + 1) as f64 / df).ln() / (2. * df).log2();
                if df * 2. > self.nodes.len() as f64 {
                    continue;
                }
                for id in ids {
                    if *id < before {
                        *rank.entry(*id).or_default() += weight;
                    }
                }
            }
            let mut order: Vec<_> = rank.into_iter().collect();
            order.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
            for (i, (id, mass)) in order.into_iter().take(6).enumerate() {
                // Bound a soft match below an explicit correction or quote.
                *scores.entry(id).or_default() += (1. - (-mass).exp()) * 61. / (61 + i) as f64;
            }
        }
        let mut sorted: Vec<_> = scores.into_iter().collect();
        sorted.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
        sorted
            .into_iter()
            .take(3)
            .map(|(id, w)| (id, w.min(1.)))
            .collect()
    }

    /// Claude-loops' weighted adjacency, with inverse strength as traversal
    /// cost instead of screen-space attraction. Evidence for a pair adds up.
    /// A sparse multi-source Dijkstra walk can cross a branch via a correction
    /// but never changes the directed Signal path returned by `path`.
    pub fn nearest(&self, seeds: &HashSet<usize>) -> Vec<(usize, String)> {
        let mut queue = BinaryHeap::new();
        let mut best = HashMap::new();
        for &seed in seeds {
            best.insert(seed, 0u64);
            queue.push(Reverse((0u64, seed, seed)));
        }
        let mut nearby = Vec::new();
        while let Some(Reverse((cost, id, via))) = queue.pop() {
            if cost != best[&id] {
                continue;
            }
            if id != via {
                let (relation, w) = self.connection(id, via);
                nearby.push((
                    id,
                    format!("{relation} w={w:.2} d={:.2}", cost as f64 / 1e6),
                ));
                if nearby.len() == 12 {
                    break;
                }
            }
            for n in self.parent(id).into_iter().chain(self.children(id)).chain(
                self.links
                    .range((id, 0)..=(id, usize::MAX))
                    .map(|(&(_, n), _)| n),
            ) {
                let (_, w) = self.connection(id, n);
                let next = cost.saturating_add((1e6 / w).round() as u64);
                if best.get(&n).is_none_or(|d| next < *d) {
                    best.insert(n, next);
                    queue.push(Reverse((next, n, id)));
                }
            }
        }
        nearby
    }

    fn connection(&self, a: usize, b: usize) -> (String, f64) {
        let (new, old) = (a.max(b), a.min(b));
        let (kind, mut w) = self.links.get(&(new, old)).copied().unwrap_or(("", 0.));
        let mut label = String::new();
        if self.parent(a) == Some(b) || self.parent(b) == Some(a) {
            let (child, parent) = if self.parent(a) == Some(b) {
                (a, b)
            } else {
                (b, a)
            };
            label = format!("M{child} quotes M{parent}");
            w += 3.;
        }
        if !kind.is_empty() {
            label.push_str(&format!(" M{new} {kind} M{old}"));
        }
        if [(a, b), (b, a)].iter().any(|&(from, to)| {
            self.nodes[&from]
                .mentions
                .iter()
                .any(|m| m.uuid == identity(&self.nodes[&to]))
        }) {
            w += 0.5;
        }
        (label, w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_prefers_a_correction_via_the_quote_over_a_direct_topic_match() {
        let mut archive = Archive::default();
        let mut history = Vec::new();
        for (timestamp, text) in [
            (1, "Tuesday"),
            (2, "Wednesday instead"),
            (3, "garage"),
            (4, "automobile"),
        ] {
            let m = Message {
                timestamp,
                text: text.into(),
                sender: "a".into(),
                quote: (timestamp == 4).then(|| Quote {
                    id: 2,
                    author: "a".into(),
                    text: String::new(),
                }),
                ..Default::default()
            };
            if timestamp == 4 {
                archive.graph("g").absorb(r#"{"summary":"changed date","topics":[[3,"automobile"]],"links":[[2,"supersedes",1],[4,"contradicts",3]]}"#,&history);
            }
            archive.insert("g", m.clone());
            archive.graph("g").append(&mut history, &m, false);
        }
        let graph = archive.graph("g");
        let near = graph.nearest(&HashSet::from([4]));
        assert_eq!(near.iter().map(|x| x.0).collect::<Vec<_>>(), [2, 1, 3]);
        assert_eq!(near[1].1.trim(), "M2 supersedes M1 w=2.00 d=0.83");
        assert!(near[2].1.contains("related_to"));
        assert_eq!(graph.parent(4), Some(2));
        assert_eq!(graph.parent(2), None);
        assert_eq!(graph.nearest(&HashSet::from([1]))[0].0, 2);
    }
}
