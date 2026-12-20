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

use crate::{
    crypto::Private,
    retention::{self, Change, Files, Policy, Vault},
};
use std::hash::{BuildHasher, RandomState};

#[derive(Default)]
pub struct Archive {
    pub chats: HashMap<String, Graph>,
    vault: Option<Vault>,
    pub revision: u64,
}

#[derive(Default)]
pub struct Graph {
    next: usize,
    pub sizes: HashMap<usize, usize>,
    policy: Policy,
    files: Option<Files>,
    volatile: HashMap<usize, Private>,
    deadlines: BTreeSet<(i64, usize)>,
    recalled: HashSet<usize>,
    // Only routing metadata here. Message bodies are opened on demand.
    pub nodes: BTreeMap<usize, Message>,
    times: HashMap<i64, Vec<usize>>,
    replies: HashMap<i64, Vec<usize>>,
    people: HashMap<String, usize>,
    hash: RandomState,
    words: HashMap<u64, Vec<usize>>,
    phrases: HashMap<usize, Vec<u64>>,
    concepts: HashMap<u64, Vec<usize>>,
    links: BTreeMap<(usize, usize), (&'static str, f64)>,
}

fn identity(m: &Message) -> &str {
    m.sender_uuid.as_deref().unwrap_or(&m.sender)
}

const SAME_AUTHOR: f64 = 1.6;
const SHARED_TARGET: f64 = 1.3;
const MENTION: f64 = 0.5;

impl Archive {
    pub fn open(vault: Vault) -> Self {
        let mut chats = HashMap::new();
        vault
            .restore(|chat, policy, files, ids| {
                let mut g = Graph {
                    next: policy.boundary,
                    policy,
                    files: Some(files),
                    ..Default::default()
                };
                for id in ids {
                    let m = g.message(id);
                    g.next = g.next.max(id);
                    if retention::deadline(&m) <= retention::now() {
                        g.files.as_ref().unwrap().remove(id);
                        continue;
                    }
                    g.index(id, m);
                }
                chats.insert(chat, g);
            })
            .expect("Cannot restore sealed Signal history");
        Self {
            chats,
            vault: Some(vault),
            revision: 0,
        }
    }
    /// The ids one person shows up under: their UUID, and any number Signal gave with it.
    pub fn aliases(&self, who: &str) -> Vec<String> {
        let mut ids = vec![who.to_string()];
        for g in self.chats.values() {
            for m in g.nodes.values() {
                if m.sender_uuid.as_deref() == Some(who) && !ids.contains(&m.sender) {
                    ids.push(m.sender.clone());
                }
            }
        }
        ids.retain(|i| !i.is_empty());
        ids
    }

    pub fn graph(&mut self, chat: &str) -> &mut Graph {
        self.chats.entry(chat.into()).or_insert_with(|| {
            let mut g = Graph::default();
            if let Some(v) = &self.vault {
                v.policy(chat, &g.policy);
                g.files = Some(v.chat(chat));
            }
            g
        })
    }
    fn save_policy(&self, chat: &str) {
        if let Some(v) = &self.vault {
            v.policy(chat, &self.chats[chat].policy);
        }
    }
    pub fn forget(&mut self, chat: &str) {
        let g = self.graph(chat);
        g.policy.boundary = g.next;
        g.recalled.clear();
        g.links.clear();
        g.words.clear();
        g.phrases.clear();
        g.concepts.clear();
        self.revision += 1;
        self.save_policy(chat);
    }
    pub fn group_timers(&mut self, groups: &[crate::signal::Group]) {
        let now = retention::now();
        for group in groups {
            if let Some(ttl) = group.timer {
                self.timer(&group.id, now, ttl);
            }
        }
    }
    pub fn observed_timer(&self, chat: &str) -> Option<u64> {
        self.chats.get(chat)?.policy.timer
    }
    fn timer(&mut self, chat: &str, ts: i64, ttl: u64) {
        let g = self.graph(chat);
        if ts >= g.policy.updated {
            g.policy.updated = ts;
            if g.policy.timer == Some(ttl) {
                return;
            }
            g.policy.timer = Some(ttl);
            self.save_policy(chat);
        }
    }
    pub fn insert(&mut self, chat: &str, mut m: Message) {
        if let Some(ttl) = m.ttl {
            self.timer(chat, m.timestamp, ttl);
        }
        let g = self.graph(chat);
        if g.id(&m).is_some() {
            return;
        }
        m.ttl = m.ttl.or(g.policy.timer);
        // A quote is an edge, not another copy surviving its parent's expiry.
        if let Some(q) = &mut m.quote {
            q.text = String::new();
        }
        m.attachments.clear();
        g.next += 1;
        g.save(g.next, m);
        self.revision += 1;
    }
    pub fn change(&mut self, chat: &str, change: Change) -> bool {
        let (target, edit) = match change {
            Change::Timer(ts, ttl) => {
                self.timer(chat, ts, ttl);
                return false;
            }
            Change::Delete(q) => (q, None),
            Change::Edit(q, text) => (q, Some(text)),
        };
        let Some(g) = self.chats.get_mut(chat) else {
            return false;
        };
        let Some(id) = g.resolve(&target) else {
            return false;
        };
        let replacement = edit.map(|text| Message {
            text,
            ..g.message(id)
        });
        g.remove(id, replacement.is_none());
        if let Some(m) = replacement {
            g.save(id, m);
        }
        self.revision += 1;
        true
    }
    pub fn expire(&mut self, now: i64) -> Vec<String> {
        let mut changed = Vec::new();
        for (chat, g) in &mut self.chats {
            if g.deadline() > now {
                continue;
            }
            while let Some(&(t, id)) = g.deadlines.first() {
                if t > now {
                    break;
                }
                g.remove(id, true);
            }
            changed.push(chat.clone());
        }
        self.revision += changed.len() as u64;
        changed
    }
    pub fn react(&mut self, r: &crate::signal::Reaction) {
        let Some(g) = self.chats.get_mut(&r.chat) else {
            return;
        };
        let Some(&[id]) = g.times.get(&r.target_timestamp).map(Vec::as_slice) else {
            return;
        };
        let mut m = g.message(id);
        crate::signal::apply_reaction(&mut m, r);
        g.write(id, &m);
    }
    pub fn resolve(&self, chat: &str, q: &Quote) -> Option<Message> {
        let g = self.chats.get(chat)?;
        Some(g.message(g.resolve(q)?))
    }
    pub fn chain<'a>(&'a self, chat: &str, first: &'a Quote) -> (Vec<Message>, Option<&'a Quote>) {
        let Some(g) = self.chats.get(chat) else {
            return (vec![], Some(first));
        };
        let (path, missing) = g.path(first);
        (path.into_iter().map(|id| g.message(id)).collect(), missing)
    }
}

impl Graph {
    pub fn restore_recent(&self, log: &mut Vec<ChatMessage>, pending: &[Message]) {
        let ids = self
            .nodes
            .iter()
            .rev()
            .filter(|(id, _)| {
                self.visible(**id) && !pending.iter().any(|m| self.id(m) == Some(**id))
            })
            .take(20)
            .map(|(&id, _)| id)
            .collect::<Vec<_>>();
        for id in ids.into_iter().rev() {
            let m = self.message(id);
            self.append(log, &m, identity(&m) == bot_identity().0);
        }
    }
    pub fn deadline(&self) -> i64 {
        self.deadlines.first().map_or(i64::MAX, |x| x.0)
    }
    pub fn visible(&self, id: usize) -> bool {
        id > self.policy.boundary || self.recalled.contains(&id)
    }
    pub fn message(&self, id: usize) -> Message {
        if let Some(m) = self.volatile.get(&id) {
            return m.read();
        }
        self.files.as_ref().unwrap().read(id)
    }
    fn write(&mut self, id: usize, m: &Message) {
        if let Some(files) = self.files.as_ref().filter(|_| m.ttl.is_some()) {
            files.write(id, m);
        } else {
            self.volatile.insert(id, Private::new(m));
        }
    }
    fn save(&mut self, id: usize, m: Message) {
        self.write(id, &m);
        self.index(id, m);
    }
    fn index(&mut self, id: usize, mut m: Message) {
        let n = self.people.len() + 1;
        self.people.entry(identity(&m).into()).or_insert(n);
        self.times.entry(m.timestamp).or_default().push(id);
        if let Some(q) = &m.quote {
            self.replies.entry(q.id).or_default().push(id);
            if id > self.policy.boundary
                && self.policy.boundary > 0
                && self.resolve(q).is_some_and(|p| !self.visible(p))
            {
                for old in self.path(q).0 {
                    if old <= self.policy.boundary && self.recalled.insert(old) {
                        self.index_terms(old, &self.message(old));
                    }
                }
            }
        }
        if self.visible(id) {
            self.index_terms(id, &m);
        }
        let deadline = retention::deadline(&m);
        if deadline < i64::MAX {
            self.deadlines.insert((deadline, id));
        }
        self.sizes.insert(id, m.text.len());
        zeroize::Zeroize::zeroize(&mut m.text);
        m.text = String::new();
        m.reactions.clear();
        self.nodes.insert(id, m);
    }
    fn index_terms(&mut self, id: usize, m: &Message) {
        self.phrases
            .insert(id, crate::novelty::phrases(&self.hash, &m.text));
        for (other, strength) in self.matches(m, id).into_iter().take(3) {
            self.link(id, other, ("related_to", strength));
        }
        for word in self.terms(&m.text) {
            self.words.entry(word).or_default().push(id);
        }
    }
    fn remove(&mut self, id: usize, erase: bool) {
        if self.volatile.remove(&id).is_none() && erase {
            self.files.as_ref().unwrap().remove(id);
        }
        self.sizes.remove(&id);
        self.phrases.remove(&id);
        let m = self.nodes.remove(&id).unwrap();
        self.deadlines.remove(&(retention::deadline(&m), id));
        self.recalled.remove(&id);
        let prune = |bucket: &mut Vec<usize>| {
            bucket.retain(|n| *n != id);
            !bucket.is_empty()
        };
        self.times.retain(|_, v| prune(v));
        self.replies.retain(|_, v| prune(v));
        self.words.retain(|_, v| prune(v));
        self.concepts.retain(|_, v| prune(v));
        self.links.retain(|(a, b), _| *a != id && *b != id);
    }
    // Random per-chat fingerprints, never a readable vocabulary. Include ordered
    // word pairs so recurring phrases survive even when individual terms are common.
    fn terms(&self, text: &str) -> BTreeSet<u64> {
        let mut result = BTreeSet::new();
        let mut last = None;
        for word in text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 3)
        {
            let hash = self.hash.hash_one(word.to_lowercase());
            result.insert(hash);
            if let Some(prev) = last {
                result.insert(self.hash.hash_one((prev, hash)));
            }
            last = Some(hash);
        }
        result
    }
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
            .or_else(|| {
                (q.author == "unknown" && ids.len() == 1 && self.visible(ids[0])).then(|| ids[0])
            })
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
            .filter(move |child| self.visible(*child) && self.parent(*child) == Some(id))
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
        let label = self
            .id(m)
            .map(|id| format!("MsgRef{id} "))
            .unwrap_or_default();
        let mut header = format!(
            "{label}{} at {}",
            self.person(identity(m), sender_label(m)),
            m.timestamp
        );
        if let Some(q) = &m.quote {
            if let Some(id) = self.resolve(q) {
                let p = &self.nodes[&id];
                header.push_str(&format!(
                    " replying to {} at {} MsgRef{id}",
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
                for word in self.terms(topic) {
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
    fn matches(&self, query: &Message, before: usize) -> Vec<(usize, f64)> {
        let wanted = self.terms(&query.text);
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
                if before != usize::MAX && df > 64. && df * 2. > self.nodes.len() as f64 {
                    continue;
                }
                for id in ids {
                    if *id < before {
                        *rank.entry(*id).or_default() += weight;
                    }
                }
            }
            // Shared participants strengthen a topic; they do not imply a reply.
            for (&id, weight) in &mut rank {
                let old = &self.nodes[&id];
                if identity(old) == identity(query) {
                    *weight *= SAME_AUTHOR;
                }
                if query.mentions.iter().any(|t| {
                    t.uuid == identity(old) || old.mentions.iter().any(|x| x.uuid == t.uuid)
                }) {
                    *weight *= SHARED_TARGET;
                }
            }
            let mut order: Vec<_> = rank.into_iter().collect();
            order.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
            let mut seen = crate::novelty::Evidence::default();
            let mut distinct = Vec::new();
            let mut copies = Vec::new();
            for (id, mass) in order {
                if self.phrases.get(&id).is_none_or(|keys| seen.adds(keys)) {
                    distinct.push((id, mass));
                    if before != usize::MAX && distinct.len() == 6 {
                        break;
                    }
                } else {
                    copies.push((id, mass * 0.1))
                }
            }
            // In a recurring thread keep a route back to its first occurrence.
            if before != usize::MAX {
                copies.reverse();
            }
            for (i, (id, mass)) in distinct
                .into_iter()
                .chain(copies)
                .take(if before == usize::MAX { usize::MAX } else { 6 })
                .enumerate()
            {
                // Bound a soft match below an explicit correction or quote.
                *scores.entry(id).or_default() += (1. - (-mass).exp()) * 61. / (61 + i) as f64;
            }
        }
        let mut sorted: Vec<_> = scores.into_iter().collect();
        sorted.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
        sorted.into_iter().map(|(id, w)| (id, w.min(1.))).collect()
    }

    pub fn lookup(&self, topic: Option<&str>, page: usize) -> Option<String> {
        let offset = page.checked_mul(10)?;
        let ids: Vec<_> = if let Some(text) = topic {
            self.matches(
                &Message {
                    text: text.into(),
                    ..Default::default()
                },
                usize::MAX,
            )
            .into_iter()
            .map(|(id, _)| id)
            .filter(|&id| self.visible(id))
            .skip(offset)
            .take(10)
            .collect()
        } else {
            self.nodes
                .keys()
                .copied()
                .filter(|&id| self.visible(id))
                .skip(offset)
                .take(10)
                .collect()
        };
        (!ids.is_empty()).then(|| {
            ids.into_iter()
                .map(|id| self.line(&self.message(id)))
                .collect::<Vec<_>>()
                .join("\n")
        })
    }

    /// Claude-loops' weighted adjacency, with inverse strength as traversal
    /// cost instead of screen-space attraction. Evidence for a pair adds up.
    /// A sparse multi-source Dijkstra walk can cross a branch via a correction
    /// but never changes the directed Signal path returned by `path`.
    pub fn nearest(&self, seeds: &HashSet<usize>) -> Vec<(usize, String)> {
        let mut nearby = Vec::new();
        let mut seen = crate::novelty::Evidence::default();
        let mut origin = None;
        let mut visits = 0;
        walk(
            seeds.iter().copied(),
            |id| {
                self.parent(id)
                    .into_iter()
                    .chain(self.children(id))
                    .chain(
                        self.links
                            .range((id, 0)..=(id, usize::MAX))
                            .map(|(&(_, n), _)| n),
                    )
                    .filter(|&n| self.visible(n))
                    .map(move |n| (n, self.connection(id, n).1))
            },
            |cost, id, via| {
                if id != via {
                    visits += 1;
                    let correction = self
                        .links
                        .get(&(id, via))
                        .is_some_and(|(kind, _)| matches!(*kind, "supersedes" | "contradicts"));
                    if !correction && self.phrases.get(&id).is_some_and(|keys| !seen.adds(keys)) {
                        if origin.is_none_or(|(old, _, _)| id < old) {
                            origin = Some((id, via, cost));
                        }
                        return visits < NEIGHBORS * 8;
                    }
                    let (relation, w) = self.connection(id, via);
                    nearby.push((
                        id,
                        format!("{relation} w={w:.2} d={:.2}", cost as f64 / 1e6),
                    ));
                }
                nearby.len() < NEIGHBORS
            },
        );
        if nearby.len() < NEIGHBORS {
            if let Some((id, via, cost)) = origin {
                let (relation, w) = self.connection(id, via);
                nearby.push((
                    id,
                    format!("{relation} w={w:.2} d={:.2}", cost as f64 / 1e6),
                ));
            }
        }
        nearby
    }

    /// What `who` said in this chat that is still visible and unexpired, oldest first, each
    /// with its explicit quote, never a guess based on adjacency. Take the
    /// newest distinct samples so one looping exchange cannot fill the card.
    pub fn spoken_by(
        &self,
        who: &[&str],
        now: i64,
        limit: usize,
    ) -> Vec<(Option<Message>, Message)> {
        let live = |id: &usize, m: &Message| self.visible(*id) && retention::deadline(m) > now;
        let mut said = Vec::new();
        let mut seen = crate::novelty::Evidence::default();
        for (&id, m) in self.nodes.iter().rev() {
            if said.len() >= limit {
                break;
            }
            if !live(&id, m) {
                continue;
            }
            if who.contains(&identity(m))
                && self.phrases.get(&id).is_none_or(|keys| seen.adds(keys))
            {
                let answered = self
                    .parent(id)
                    .filter(|p| *p != id && self.nodes.get(p).is_some_and(|pm| live(p, pm)));
                said.push((answered, id));
            }
        }
        said.into_iter()
            .rev()
            .map(|(answered, id)| (answered.map(|a| self.message(a)), self.message(id)))
            .collect()
    }

    /// Only their own messages, newest last, that are visible, unexpired and pass `keep`.
    pub fn lines_by(
        &self,
        who: &[&str],
        now: i64,
        keep: impl Fn(&Message) -> bool,
    ) -> Vec<Message> {
        self.nodes
            .iter()
            .filter(|(id, m)| {
                who.contains(&identity(m))
                    && self.visible(**id)
                    && retention::deadline(m) > now
                    && keep(m)
            })
            .map(|(&id, _)| self.message(id))
            .collect()
    }

    /// Reindex for display, never exposing Signal IDs. Dormant records are
    /// counted separately and cannot participate in any retrieved edge.
    pub fn shape(&self, now: i64) -> (usize, usize) {
        let mut active = 0;
        let mut dormant = 0;
        for (&id, m) in &self.nodes {
            if retention::deadline(m) <= now {
                continue;
            }
            if self.visible(id) {
                active += 1
            } else {
                dormant += 1
            }
        }
        (active, dormant)
    }
    pub fn topology(&self, now: i64) -> Topology {
        let ids: BTreeMap<_, _> = self
            .nodes
            .iter()
            .filter(|(id, m)| self.visible(**id) && retention::deadline(m) > now)
            .enumerate()
            .map(|(i, (&id, _))| (id, i))
            .collect();
        let mut pairs = BTreeSet::new();
        let mut authors = BTreeMap::<&str, Vec<usize>>::new();
        let mut recipients = BTreeMap::<&str, Vec<usize>>::new();
        let mut exchanges = BTreeMap::<(&str, &str), Vec<usize>>::new();
        for &a in ids.keys() {
            let m = &self.nodes[&a];
            let author = identity(m);
            let i = ids[&a];
            if !author.is_empty() {
                authors.entry(author).or_default().push(i);
            }
            // A group broadcast has no inferred addressee. A resolved quote and
            // an explicit mention of the same person describe one recipient.
            let targets: BTreeSet<_> = m
                .mentions
                .iter()
                .map(|t| t.uuid.as_str())
                .chain(
                    self.parent(a)
                        .filter(|b| ids.contains_key(b))
                        .map(|b| identity(&self.nodes[&b])),
                )
                .filter(|&t| !t.is_empty() && t != author)
                .collect();
            for target in targets {
                recipients.entry(target).or_default().push(i);
                if !author.is_empty() {
                    exchanges
                        .entry((author.min(target), author.max(target)))
                        .or_default()
                        .push(i);
                }
            }
            let links = self
                .links
                .range((a, 0)..=(a, usize::MAX))
                .map(|(&(_, n), _)| n);
            for b in self.parent(a).into_iter().chain(links) {
                if a != b && ids.contains_key(&b) {
                    pairs.insert((a.min(b), a.max(b)));
                }
            }
        }
        let edges = pairs
            .into_iter()
            .map(|(a, b)| PortraitEdge {
                a: ids[&a],
                b: ids[&b],
                weight: self.connection(a, b).1,
                semantic: match self.links.get(&(a, b)) {
                    Some(("related_to", weight)) => *weight,
                    _ => 0.,
                },
            })
            .collect();
        // Participant forces are anonymous sets of message indices. They never
        // create quote edges or add candidates to the retrieval walk.
        let mut affinities = Vec::new();
        // A DM has one known counterpart even without a tag or quote.
        if ids.len() > 1 && ids.keys().all(|id| self.nodes[id].group_id.is_none()) {
            affinities.push(((0..ids.len()).collect(), MENTION as f32));
        }
        // A mention can address someone who hasn't explicitly replied. Join
        // their posts and the messages to them through one participant centre.
        for (target, incoming) in &recipients {
            if let Some(posts) = authors.get(target) {
                let mut members = posts.clone();
                members.extend(incoming);
                members.sort_unstable();
                affinities.push((members, MENTION as f32));
            }
        }
        for (members, pull) in authors
            .into_values()
            .map(|v| (v, SAME_AUTHOR - 1.))
            .chain(recipients.into_values().map(|v| (v, SHARED_TARGET - 1.)))
            .chain(exchanges.into_values().map(|v| (v, MENTION)))
        {
            if members.len() > 1 {
                affinities.push((members, pull as f32));
            }
        }
        affinities.sort_by(|a, b| a.0.cmp(&b.0));
        // Symmetry breaking only. Never map a record number to a coordinate.
        let seeds = ids
            .keys()
            .map(|id| {
                use std::hash::{Hash, Hasher};
                let mut h = std::hash::DefaultHasher::new();
                id.hash(&mut h);
                h.finish()
            })
            .collect();
        Topology {
            edges,
            affinities,
            seeds,
        }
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
            label = format!("MsgRef{child} quotes MsgRef{parent}");
            w += 3.;
        }
        if !kind.is_empty() {
            label.push_str(&format!(" MsgRef{new} {kind} MsgRef{old}"));
        }
        if [(a, b), (b, a)].iter().any(|&(from, to)| {
            self.nodes[&from]
                .mentions
                .iter()
                .any(|m| m.uuid == identity(&self.nodes[&to]))
        }) {
            w += MENTION;
        }
        (label, w)
    }
}

pub struct Topology {
    pub edges: Vec<PortraitEdge>,
    pub affinities: Vec<(Vec<usize>, f32)>,
    pub seeds: Vec<u64>,
}

pub struct PortraitEdge {
    pub a: usize,
    pub b: usize,
    pub weight: f64,
    /// Only topic affinity toggles off. Explicit and typed relations stay.
    pub semantic: f64,
}
pub const NEIGHBORS: usize = 12;

// The portrait and retrieval must agree even on indirect paths and equal-cost ties.
pub fn walk<I: Iterator<Item = (usize, f64)>>(
    seeds: impl Iterator<Item = usize>,
    neighbors: impl Fn(usize) -> I,
    mut visit: impl FnMut(u64, usize, usize) -> bool,
) {
    let mut queue = BinaryHeap::new();
    let mut best = HashMap::new();
    for seed in seeds {
        best.insert(seed, 0u64);
        queue.push(Reverse((0u64, seed, seed)));
    }
    while let Some(Reverse((cost, id, via))) = queue.pop() {
        if cost != best[&id] {
            continue;
        }
        if !visit(cost, id, via) {
            break;
        }
        for (n, w) in neighbors(id) {
            let next = cost.saturating_add((1e6 / w).round() as u64);
            if best.get(&n).is_none_or(|d| next < *d) {
                best.insert(n, next);
                queue.push(Reverse((next, n, id)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_turns_cannot_fill_the_topic_page_or_mimic_sample() {
        let mut a = Archive::default();
        for ts in 1..=32 {
            a.insert(
                "room",
                Message {
                    sender: "member".into(),
                    timestamp: ts,
                    text: if ts == 1 {
                        "train tickets are refundable"
                    } else {
                        "the train will arrive when it arrives"
                    }
                    .into(),
                    ..Default::default()
                },
            );
        }
        let g = a.graph("room");
        let page = g.lookup(Some("train"), 0).unwrap();
        assert!(page.lines().take(2).any(|s| s.contains("refundable")));
        let sample = g.spoken_by(&["member"], 33, 10);
        assert_eq!(sample.len(), 2);
        assert_eq!(sample[0].1.timestamp, 1);
        assert_eq!(g.nodes.len(), 32);
    }

    #[test]
    fn spoken_by_pairs_each_message_with_what_it_answered() {
        let mut archive = Archive::default();
        let say = |timestamp: i64, who: &str, text: &str, quote: Option<i64>| Message {
            timestamp,
            text: text.into(),
            sender: who.into(),
            sender_uuid: Some(who.into()),
            quote: quote.map(|id| Quote {
                id,
                author: "anna".into(),
                text: String::new(),
            }),
            ..Default::default()
        };
        archive.insert("g", say(1, "anna", "dinner?", None));
        archive.insert("g", say(2, "petr", "pizza", None));
        archive.insert("g", say(3, "anna", "movie after?", None));
        archive.insert("g", say(4, "eva", "sure", None));
        archive.insert("g", say(5, "petr", "yes to dinner", Some(1)));
        archive.insert("g", say(6, "petr", "and the movie", None));
        let said = archive.graph("g").spoken_by(&["petr"], 10, 10);
        let pairs: Vec<(Option<&str>, &str)> = said
            .iter()
            .map(|(a, m)| (a.as_ref().map(|a| a.text.as_str()), m.text.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                (None, "pizza"),
                (Some("dinner?"), "yes to dinner"),
                (None, "and the movie"),
            ]
        );
        // The limit keeps the most recent; other people's messages are never subjects
        assert_eq!(archive.graph("g").spoken_by(&["petr"], 10, 1).len(), 1);
        assert_eq!(
            archive.graph("g").spoken_by(&["petr"], 10, 1)[0].1.text,
            "and the movie"
        );
        assert!(archive.graph("g").spoken_by(&["nobody"], 10, 10).is_empty());
    }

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
        assert_eq!(near[1].1.trim(), "MsgRef2 supersedes MsgRef1 w=2.00 d=0.83");
        assert!(near[2].1.contains("related_to"));
        assert_eq!(graph.parent(4), Some(2));
        assert_eq!(graph.parent(2), None);
        assert_eq!(graph.nearest(&HashSet::from([1]))[0].0, 2);
    }
}
