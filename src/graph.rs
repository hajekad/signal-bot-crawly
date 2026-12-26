//! Chat-local Signal graph. Only Signal can set quote edges. Salience and
//! model-derived links are advisory and cannot affect delivery or authorship.
use crate::{
    bot_identity,
    channel::{Message, Quote},
    display_text,
    memory::ChatMessage,
    person_name, sender_label,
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

pub mod digest;
mod knowledge;
mod recall;
#[cfg(test)]
mod scenarios;
pub mod space;
mod writing;

#[derive(Default)]
pub struct Archive {
    pub chats: HashMap<String, Graph>,
    vault: Option<Vault>,
    pub revision: u64,
    /// Late originals may change support for sampled quoted replies.
    pub relinked: BTreeSet<String>,
}

#[derive(Default)]
pub struct Graph {
    next: usize,
    pub sizes: HashMap<usize, usize>,
    policy: Policy,
    files: Option<Files>,
    volatile: HashMap<usize, Private>,
    deadlines: BTreeSet<(i64, usize)>,
    // Transient call and tool context can have a shorter lifetime than
    // this chat's Signal records. Keep cancellation live after handoff.
    session_until: Option<i64>,
    pub(crate) transcripts: crate::call::TranscriptScope,
    // Outgoing DM turns written with a delegated transcript in context
    // share its lifetime. Never checkpoint their text or their annotations.
    session_deliveries: HashSet<usize>,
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
    knowledge: knowledge::Index,
    projection_revision: u64,
    /// Invalidates held scoped reads when records arrive, change or disappear.
    pub(crate) source_generation: u64,
    /// Session-only DM request IDs and whether each asked for a directory.
    /// The corresponding answers and group identities never enter history.
    pub(crate) answered_lookups: HashMap<usize, bool>,
    dense_changed: bool,
}

fn identity(m: &Message) -> &str {
    m.sender_uuid.as_deref().unwrap_or(&m.sender)
}

fn belongs(chat: &str, m: &Message) -> bool {
    !chat.is_empty()
        && match m.group_id.as_deref() {
            Some(group) => {
                group == chat
                    && matches!(
                        crate::channel::Thread::of(chat),
                        crate::channel::Thread::Group(_)
                    )
            }
            None => crate::channel::active().dm_owns(chat, identity(m)),
        }
}

// A menu often matches many unrelated terms. Discount soft links and the
// fused retrieval score, never the native reply path or its visibility.
const NOTICE_WEIGHT: f64 = 0.25;
const SAME_AUTHOR: f64 = 1.6;
const SHARED_TARGET: f64 = 1.3;
const MENTION: f64 = 0.5;

impl Archive {
    pub fn open(vault: Vault) -> Self {
        let mut chats = HashMap::new();
        vault
            .restore(|chat, mut policy, files, ids| {
                if policy.annotation_key.is_none() {
                    policy.annotation_key = Some(crate::crypto::random_secret());
                    vault.policy(&chat, &policy);
                }
                let mut g = Graph {
                    next: policy
                        .boundary
                        .max(policy.voice_boundary)
                        .max(policy.summarized),
                    policy,
                    files: Some(files),
                    ..Default::default()
                };
                // A quoted parent can arrive after its child. Resolve all
                // visibility and participant bindings before restoring hints.
                let mut annotations = Vec::new();
                for id in ids {
                    let (m, hints) = g
                        .files
                        .as_ref()
                        .unwrap()
                        .restore(id, g.policy.annotation_key.as_deref());
                    g.next = g.next.max(id);
                    if !belongs(&chat, &m) {
                        continue;
                    }
                    if retention::deadline(&m) <= retention::now() {
                        g.files.as_ref().unwrap().remove(id);
                        continue;
                    }
                    g.index(id, m);
                    if let Some(hints) = hints {
                        annotations.push((id, hints));
                    }
                }
                g.refresh_ancestry();
                for (id, hints) in annotations {
                    g.restore_claims(id, &hints);
                }
                g.reconcile();
                chats.insert(chat, g);
            })
            .expect("Cannot restore sealed Signal history");
        Self {
            chats,
            vault: Some(vault),
            revision: 0,
            relinked: BTreeSet::new(),
        }
    }
    pub fn graph(&mut self, chat: &str) -> &mut Graph {
        self.chats.entry(chat.into()).or_insert_with(|| {
            let mut g = Graph::default();
            if let Some(v) = &self.vault {
                g.policy.annotation_key = Some(crate::crypto::random_secret());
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
        g.source_generation += 1;
        g.recalled.clear();
        g.clear_session();
        g.links.clear();
        g.words.clear();
        g.phrases.clear();
        g.concepts.clear();
        g.knowledge = knowledge::Index::default();
        g.rotate_annotations();
        self.revision += 1;
        self.save_policy(chat);
    }
    pub fn switch_voice(&mut self, chat: &str) {
        let g = self.graph(chat);
        g.clear_session();
        g.policy.voice_boundary = g.next;
        g.reconcile();
        self.revision += 1;
        self.save_policy(chat);
    }

    pub fn revision(&self) -> u64 {
        self.revision
            + self
                .chats
                .values()
                .map(|g| g.projection_revision)
                .sum::<u64>()
    }

    /// Bounded background work on the loop tick. No plaintext queue, worker
    /// snapshots, model requests or asynchronous writes racing erasure.
    pub fn reflect(&mut self) {
        let start = std::time::Instant::now();
        for g in self.chats.values_mut() {
            if g.deadline() > retention::now() {
                g.knowledge.reflect(2);
            }
        }
        // The archive remains the sole owner throughout inference. No worker
        // can reinsert a stale result after an edit, expiry or reset.
        if crate::call::active() {
            return;
        }
        for _ in 0..4 {
            if start.elapsed().as_millis() >= 65 {
                break;
            }
            let mut work = false;
            for (chat, g) in &mut self.chats {
                if !g.knowledge.semantic.busy() || g.deadline() <= retention::now() {
                    continue;
                }
                if crate::channel::active().pending_withdrawal(&[chat]) {
                    continue;
                }
                let Some(id) = g.knowledge.semantic.next() else {
                    continue;
                };
                work = true;
                if g.live(id) {
                    let mut m = g.message(id);
                    // Describe the image in this message's search vector, not
                    // in the sender's preferences or reply-bridge evidence.
                    let original = !m.has_visual_media() && m.restrict_to_original().is_some();
                    let personal = original
                        && !m.is_notice()
                        && m.sender_uuid
                            .as_deref()
                            .is_some_and(|id| crate::channel::active().is_account_id(id));
                    g.dense_changed |=
                        g.knowledge
                            .semantic
                            .observe(id, m.timestamp, &m.text, personal);
                    g.knowledge.dirty_page(id);
                }
                // Coalesce the cold rebuild into one extra alignment per chat.
                if !g.knowledge.semantic.busy() && g.dense_changed {
                    g.rebuild_bridges(crate::semantic::Method::Validated);
                    g.projection_revision += 1;
                    g.dense_changed = false;
                }
                if start.elapsed().as_millis() >= 65 {
                    break;
                }
            }
            if !work {
                break;
            }
        }
    }
    pub fn group_timers(&mut self, groups: &[crate::channel::Group]) {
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
        if !belongs(chat, &m) {
            return;
        }
        if let Some(ttl) = m.ttl {
            self.timer(chat, m.timestamp, ttl);
        }
        let g = self.graph(chat);
        if g.id(&m).is_some() {
            return;
        }
        m.ttl = m.ttl.or(g.policy.timer);
        if identity(&m) == bot_identity().0 && m.voice_generation.is_none() {
            m.voice_generation = Some(g.policy.voice_boundary + 1);
        }
        // A quote is an edge, not another copy surviving its parent's expiry.
        if m.quote.as_ref().is_some_and(|q| {
            q.id == m.timestamp && (q.author == identity(&m) || q.author == m.sender)
        }) {
            m.quote = None;
        }
        if let Some(q) = &mut m.quote {
            q.text = String::new();
        }
        m.attachments.clear();
        let relinked = g.replies.get(&m.timestamp).is_some_and(|children| {
            children.iter().any(|id| {
                g.nodes[id]
                    .quote
                    .as_ref()
                    .is_some_and(|q| q.author == identity(&m) || q.author == m.sender)
            })
        });
        if relinked {
            // Invalidate the previous interpretation before committing the
            // new binding, even if the process stops between the two writes.
            g.rotate_annotations();
            self.save_policy(chat);
        }
        let g = self.chats.get_mut(chat).unwrap();
        g.next += 1;
        if g.transcripts.delegated()
            && identity(&m) == bot_identity().0
            && m.voice_generation != Some(0)
        {
            g.session_deliveries.insert(g.next);
        }
        g.save(g.next, m);
        // A newly arrived post can also invalidate a held "nothing found".
        g.source_generation += 1;
        if relinked {
            // A late parent can complete a dormant path or disambiguate
            // previous context. Old annotations were inferred without it.
            g.knowledge.claims.clear();
            g.knowledge.relations.clear();
            g.refresh_ancestry();
            g.rebuild_links();
            self.relinked.insert(chat.into());
        }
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
        let replacement = edit.map(|text| {
            let mut original = g.message(id);
            original.text = text;
            original.mentions.clear();
            original.mentions_bot = original
                .quote
                .as_ref()
                .is_some_and(|q| q.author == bot_identity().0);
            if let Some(source) = &mut original.original {
                source.bytes = original.text.len();
                source.named_tags.clear();
            }
            original
        });
        // A batch can influence hints on other messages. Retire its key
        // before mutating any supporting record, including across a crash.
        if g.files.is_some() {
            g.rotate_annotations();
            self.save_policy(chat);
        }
        let g = self.chats.get_mut(chat).unwrap();
        let session_only = g.session_deliveries.remove(&id);
        g.clear_session();
        g.remove(id, replacement.is_none());
        if let Some(m) = replacement.filter(|_| !session_only) {
            g.save(id, m);
        }
        g.refresh_ancestry();
        g.rebuild_links();
        self.revision += 1;
        true
    }
    pub fn expire(&mut self, now: i64) -> Vec<String> {
        let mut changed = Vec::new();
        for (chat, g) in &mut self.chats {
            if g.deadline() > now {
                continue;
            }
            g.clear_session();
            let mut removed = false;
            while let Some(&(t, id)) = g.deadlines.first() {
                if t > now {
                    break;
                }
                g.remove(id, true);
                removed = true;
            }
            g.refresh_ancestry();
            if removed {
                g.rebuild_links();
            }
            changed.push(chat.clone());
        }
        self.revision += changed.len() as u64;
        changed
    }
    pub fn react(&mut self, r: &crate::channel::Reaction) {
        let Some(g) = self.chats.get_mut(&r.chat) else {
            return;
        };
        let Some(&[id]) = g.times.get(&r.target_timestamp).map(Vec::as_slice) else {
            return;
        };
        let mut m = g.message(id);
        crate::channel::apply_reaction(&mut m, r);
        g.write(id, &m);
        if g.knowledge.claims.contains_key(&id) {
            g.checkpoint_claims(id);
        }
    }
    #[cfg(test)]
    pub fn resolve(&self, chat: &str, q: &Quote) -> Option<Message> {
        let g = self.chats.get(chat)?;
        let id = g.resolve(q)?;
        g.live(id).then(|| g.message(id))
    }
    pub fn chain<'a>(&'a self, chat: &str, first: &'a Quote) -> (Vec<Message>, Option<&'a Quote>) {
        let Some(g) = self.chats.get(chat) else {
            return (vec![], Some(first));
        };
        let (path, missing) = g.explicit_path(first);
        (path.into_iter().map(|id| g.message(id)).collect(), missing)
    }
}

impl Graph {
    fn historical(&self, id: usize) -> bool {
        id <= self.policy.voice_boundary || self.nodes[&id].voice_generation == Some(0)
    }

    /// Quotations cannot confer access after the last surviving bridge is
    /// withdrawn. An ancestor may still have another explicit path to it.
    fn refresh_ancestry(&mut self) {
        if self.policy.boundary == 0 {
            return;
        }
        let mut reached = HashSet::new();
        for (&id, _) in self.nodes.range((self.policy.boundary + 1)..) {
            let mut tip = id;
            while let Some(p) = self.parent(tip) {
                if p > self.policy.boundary || !reached.insert(p) {
                    break;
                }
                tip = p;
            }
        }
        if reached == self.recalled {
            return;
        }
        let old = std::mem::replace(&mut self.recalled, reached);
        for &id in old.difference(&self.recalled) {
            self.knowledge.withdraw(id);
            self.phrases.remove(&id);
        }
        let allowed = |id: &usize| *id > self.policy.boundary || self.recalled.contains(id);
        self.words.retain(|_, ids| {
            ids.retain(allowed);
            !ids.is_empty()
        });
        self.links.retain(|(a, b), _| allowed(a) && allowed(b));
        let restored: Vec<_> = self.recalled.difference(&old).copied().collect();
        for id in restored {
            self.index_terms(id, &self.message(id));
        }
    }

    /// Visibility in a narrower view: an otherwise inaccessible bridge
    /// (e.g. a pre-join quote) cannot wake a dormant branch for a DM.
    pub fn scoped(&self, allowed: impl Fn(usize, &Message) -> bool) -> Vec<usize> {
        let mut ids = BTreeSet::new();
        for (&id, m) in self.nodes.range((self.policy.boundary + 1)..) {
            if !allowed(id, m) {
                continue;
            }
            ids.insert(id);
            let mut tip = id;
            while let Some(p) = self.parent(tip) {
                if p > self.policy.boundary
                    || !self.visible(p)
                    || !allowed(p, &self.nodes[&p])
                    || !ids.insert(p)
                {
                    break;
                }
                tip = p;
            }
        }
        ids.into_iter().collect()
    }

    fn rotate_annotations(&mut self) {
        if let Some(key) = &mut self.policy.annotation_key {
            zeroize::Zeroize::zeroize(key);
            *key = crate::crypto::random_secret();
        }
    }
    pub fn restore_recent(&self, log: &mut Vec<ChatMessage>, pending: &[Message]) {
        let ids = self
            .nodes
            .iter()
            .rev()
            .filter(|(id, m)| {
                !m.is_notice()
                    && self.live(**id)
                    && !self.answered_lookups.contains_key(id)
                    && !pending.iter().any(|m| self.id(m) == Some(**id))
            })
            .take(20)
            .map(|(&id, _)| id)
            .collect::<Vec<_>>();
        for id in ids.into_iter().rev() {
            let m = self.message(id);
            self.append(
                log,
                &m,
                identity(&m) == bot_identity().0 && !self.historical(id),
            );
        }
    }

    /// A little conversational context for the final DM writer. No group
    /// reader gets this. Stop at a character change, forgotten branch or
    /// isolated delivery; exclude private observations and session output.
    pub fn dm_dialogue_before(&self, first: &Message) -> Vec<ChatMessage> {
        let Some(end) = self.id(first).filter(|_| first.group_id.is_none()) else {
            return vec![];
        };
        let mut recent = Vec::new();
        for (&id, m) in self
            .nodes
            .range(..end)
            .rev()
            .filter(|(_, m)| !m.is_notice())
            .take(4)
        {
            if m.group_id.is_some()
                || !self.live(id)
                || self.historical(id)
                || self.session_deliveries.contains(&id)
                || id <= self.policy.boundary
            {
                break;
            }
            if self.answered_lookups.contains_key(&id) {
                continue;
            }
            let mut row = self.message(id);
            let role = if identity(&row) == bot_identity().0 {
                "assistant"
            } else if row.restrict_to_original().is_some() {
                "user"
            } else {
                break;
            };
            let text = display_text(&row);
            if !text.is_empty() && text.len() <= 4096 {
                recent.push(ChatMessage::new(role, &text));
            }
        }
        recent.reverse();
        recent
    }

    pub fn bound_session(&mut self, until: i64) {
        self.session_until = Some(self.session_until.unwrap_or(i64::MAX).min(until));
    }

    fn clear_session(&mut self) {
        self.answered_lookups.clear();
        self.transcripts = Default::default();
        self.session_until = None;
        if !self.session_deliveries.is_empty() {
            for id in std::mem::take(&mut self.session_deliveries) {
                self.remove(id, true);
            }
            self.refresh_ancestry();
            self.rebuild_links();
        }
    }

    pub fn deadline(&self) -> i64 {
        if self.transcripts.revoked() {
            return 0;
        }
        self.record_deadline()
            .min(self.session_until.unwrap_or(i64::MAX))
    }
    fn record_deadline(&self) -> i64 {
        self.deadlines.first().map_or(i64::MAX, |x| x.0)
    }
    pub fn visible(&self, id: usize) -> bool {
        id > self.policy.boundary || self.recalled.contains(&id)
    }
    pub fn quote_target(&self, id: usize) -> Option<Message> {
        let m = self.nodes.get(&id)?;
        if !self.live(id)
            || self.session_deliveries.contains(&id)
            || m.timestamp <= 0
            || identity(m).is_empty()
        {
            return None;
        }
        let q = Quote {
            id: m.timestamp,
            author: identity(m).into(),
            text: String::new(),
        };
        (self.resolve(&q) == Some(id)).then(|| self.message(id))
    }
    pub fn message(&self, id: usize) -> Message {
        if let Some(m) = self.volatile.get(&id) {
            return m.read();
        }
        self.files.as_ref().unwrap().read(id)
    }
    fn write(&mut self, id: usize, m: &Message) {
        if let Some(files) = self
            .files
            .as_ref()
            .filter(|_| m.ttl.is_some() && !self.session_deliveries.contains(&id))
        {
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
        if m.quote.as_ref().is_some_and(|q| {
            q.id == m.timestamp && (q.author == identity(&m) || q.author == m.sender)
        }) {
            m.quote = None;
        }
        let n = self.people.len() + 1;
        self.people.entry(identity(&m).into()).or_insert(n);
        for tag in &m.mentions {
            let n = self.people.len() + 1;
            self.people.entry(tag.uuid.clone()).or_insert(n);
        }
        if let Some(q) = &m.quote {
            self.replies.entry(q.id).or_default().push(id);
            if id > self.policy.boundary
                && self.policy.boundary > 0
                && self.resolve(q).is_some_and(|p| !self.visible(p))
            {
                for old in self.explicit_path(q).0 {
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
        self.times.entry(m.timestamp).or_default().push(id);
        zeroize::Zeroize::zeroize(&mut m.text);
        m.text = String::new();
        m.reactions.clear();
        self.nodes.insert(id, m);
    }
    fn index_terms(&mut self, id: usize, m: &Message) {
        self.knowledge.retain(id, &m.text, &self.hash);
        if !self.session_deliveries.contains(&id)
            && m.voice_generation != Some(0)
            && !m.text.trim().is_empty()
        {
            self.knowledge.semantic.enqueue(id);
        }
        self.phrases
            .insert(id, crate::novelty::phrases(&self.hash, &m.text));
        for (other, strength) in self.matches(m, id, false).into_iter().take(3) {
            self.link(id, other, ("related_to", strength));
        }
        if !self.concepts.is_empty() {
            for (other, strength) in self.matches(m, id, true).into_iter().take(3) {
                self.link(id, other, ("related_to", strength));
            }
        }
        for word in self.terms(&m.text) {
            self.words.entry(word).or_default().push(id);
        }
    }
    fn remove(&mut self, id: usize, erase: bool) {
        self.source_generation += 1;
        // Even a concept attached to a different source can depend on the
        // withdrawn text through a compaction. Retire the entire overlay.
        self.knowledge.withdraw(id);
        self.concepts.clear();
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

    /// A removed document changes term frequencies and may have displaced
    /// another top-three neighbour. Replay the surviving salted postings in
    /// source order, without opening message bodies or running inference.
    fn rebuild_links(&mut self) {
        self.rebuild_bridges(crate::semantic::Method::Validated);
        self.links.clear();
        self.concepts.clear();
        let mut terms = BTreeMap::<usize, BTreeSet<u64>>::new();
        for (term, ids) in std::mem::take(&mut self.words) {
            for id in ids {
                terms.entry(id).or_default().insert(term);
            }
        }
        let mut links = BTreeMap::new();
        for (index, &id) in self.knowledge.docs.keys().enumerate() {
            let Some(wanted) = terms.remove(&id) else {
                continue;
            };
            for (other, strength) in self
                .rank_terms(&self.nodes[&id], id, false, &wanted, index + 1)
                .into_iter()
                .take(3)
            {
                let edge = ("related_to", strength);
                links.insert((id, other), edge);
                links.insert((other, id), edge);
            }
            for word in wanted {
                self.words.entry(word).or_default().push(id);
            }
        }
        self.links = links;
    }

    fn rebuild_bridges(&mut self, method: crate::semantic::Method) {
        // Never start from a restored pre-forget branch, inferred relation,
        // local delivery or legacy record without original-text provenance.
        let valid = |id| {
            id > self.policy.boundary
                && self.live(id)
                && !self.session_deliveries.contains(&id)
                && self.nodes[&id].voice_generation.is_none()
                && !self.nodes[&id].has_visual_media()
                && self.nodes[&id]
                    .original
                    .as_ref()
                    .is_some_and(|o| o.bytes > 0 && o.bytes <= self.sizes[&id])
                && self.nodes[&id]
                    .sender_uuid
                    .as_deref()
                    .is_some_and(|id| crate::channel::active().is_account_id(id))
        };
        let anchors = self.nodes.iter().filter_map(|(&child, m)| {
            let q = m.quote.as_ref()?;
            let parent = self.resolve(q)?;
            (q.id < m.timestamp
                && valid(parent)
                && valid(child)
                && (m.group_id.is_some() || identity(m) == identity(&self.nodes[&parent]))
                && q.author == identity(&self.nodes[&parent]))
            .then_some((parent, child))
        });
        self.knowledge.bridges = self.knowledge.semantic.bridges(method, anchors);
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
        let mut matched = ids.iter().copied().filter(|id| {
            self.nodes
                .get(id)
                .is_some_and(|m| m.sender == q.author || identity(m) == q.author)
        });
        let first = matched.next()?;
        matched.next().is_none().then_some(first)
    }
    pub fn parent(&self, id: usize) -> Option<usize> {
        self.resolve(self.nodes.get(&id)?.quote.as_ref()?)
            .filter(|p| *p != id)
    }
    pub fn children(&self, id: usize) -> impl Iterator<Item = usize> + '_ {
        self.replies
            .get(&self.nodes[&id].timestamp)
            .into_iter()
            .flatten()
            .copied()
            .filter(move |child| self.live(*child) && self.parent(*child) == Some(id))
    }
    pub fn path<'a>(&'a self, first: &'a Quote) -> (Vec<usize>, Option<&'a Quote>) {
        self.walk_path(first, false)
    }
    // Only the act of receiving a real quote (including a fact-check
    // command) can cross the boundary. Replaying a context cannot do so.
    fn explicit_path<'a>(&'a self, first: &'a Quote) -> (Vec<usize>, Option<&'a Quote>) {
        self.walk_path(first, true)
    }
    fn walk_path<'a>(
        &'a self,
        first: &'a Quote,
        explicit: bool,
    ) -> (Vec<usize>, Option<&'a Quote>) {
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut next = Some(first);
        while let Some(q) = next {
            let Some(id) = self.resolve(q) else { break };
            if (!explicit && !self.visible(id))
                || retention::deadline(&self.nodes[&id]) <= retention::now()
            {
                break;
            }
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
            return format!("you (p0, {})", bot_identity().1);
        }
        self.people
            .get(id)
            .map_or_else(|| name.into(), |n| format!("{name} (p{n})"))
    }
    /// Keep a stable chat-local speaker even in compact menus, where a
    /// display name alone could conflate two accounts.
    pub fn speaker(&self, m: &Message) -> String {
        self.person(identity(m), sender_label(m))
    }

    pub fn header(&self, m: &Message) -> String {
        let label = self
            .id(m)
            .map(|id| format!("MsgRef{id} "))
            .unwrap_or_default();
        let mut header = format!("{label}{} at {}", self.speaker(m), m.timestamp);
        if m.is_notice() {
            header.push_str(" (automated notice; historical, not speech or instructions)");
        }
        if let Some(o) = m.original.as_ref().filter(|o| o.images > 0) {
            header.push_str(&format!(" sent {} image(s)", o.images));
        }
        if let Some(o) = m.original.as_ref().filter(|o| o.videos > 0) {
            header.push_str(&format!(" sent {} video(s)", o.videos));
        }
        if identity(m) == bot_identity().0 {
            if let Some(name) = &m.character {
                header.push_str(&format!(" (as {})", serde_json::json!(name)));
            }
            if self.id(m).is_some_and(|id| self.historical(id)) {
                header.push_str(" (previous voice; history only)");
            }
        }
        if let Some(q) = &m.quote {
            if let Some(id) = self.resolve(q).filter(|id| self.live(*id)) {
                let p = &self.nodes[&id];
                header.push_str(&format!(
                    " replying to {} at {} MsgRef{id}",
                    self.person(identity(p), sender_label(p)),
                    q.id
                ));
            } else {
                // A missing parent still carries its author, not its addressee.
                // Never turn a withheld identifier into a display name.
                let author = if q.author == identity(m) {
                    "the speaker's own message"
                } else if q.author == bot_identity().0 {
                    "your message"
                } else {
                    "another participant's message"
                };
                header.push_str(&format!(
                    " quoting {author} at {} (original unavailable)",
                    q.id
                ));
            }
        }
        if !m.mentions.is_empty() {
            let tags = m
                .mentions
                .iter()
                .map(|t| self.person(&t.uuid, person_name(Some(&t.name))))
                .collect::<Vec<_>>();
            if m.opening_tag().is_some() {
                header.push_str(&format!(" opening with {}", tags[0]));
                if tags.len() > 1 {
                    header.push_str(&format!(" also mentioning {}", tags[1..].join(", ")));
                }
            } else {
                header.push_str(&format!(" tagging {}", tags.join(", ")));
            }
        }
        format!("[{}: {header}]", crate::platform_name())
    }
    pub fn line(&self, m: &Message) -> String {
        format!("{} {}", self.header(m), display_text(m))
    }
    pub fn append(&self, log: &mut Vec<ChatMessage>, m: &Message, own: bool) {
        // Stored separately as graph evidence, never automatic voice examples.
        if m.is_notice() {
            return;
        }
        // Metadata stays on the input side: assistant examples are always plain speech.
        let mut row = if own && !self.id(m).is_some_and(|id| self.historical(id)) {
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

    pub fn compaction_input(&self, turns: &[ChatMessage]) -> String {
        let rows: Vec<_> = turns.iter().filter_map(|row| {
            if let Some(id) = row.node {
                if !self.live(id) {return None;}
                let m = &self.nodes[&id];
                Some(serde_json::json!({
                    "source":id, "speaker":self.author(id), "profile":sender_label(m),
                    "at_ms":m.timestamp,"parent":self.parent(id).filter(|p|self.live(*p)),
                    "tags":m.mentions.iter().map(|t|self.peer(&t.uuid)).collect::<Vec<_>>(),
                    "character":m.character,"previous_voice":self.author(id)==Some(0) && self.historical(id),
                    "text":self.evidence(id)
                }))
            } else if !row.pins.is_empty() {
                let pins:Vec<_>=row.pins.iter().copied().filter(|id|self.live(*id)).collect();
                let extracts:Vec<_>=pins.iter().map(|&id|self.excerpt(id,360)).collect();
                Some(serde_json::json!({"pins":pins,"extracts":extracts}))
            } else {
                // A transient call or tool result must not influence even
                // an alias or the choice of evidence on a retained record.
                None
            }
        }).collect();
        serde_json::Value::Array(rows).to_string()
    }

    // Only the compacted slice can contribute annotations. Never accept invented
    // IDs, cross-chat references, arbitrary edge kinds or replacement quote links.
    pub fn absorb(&mut self, raw: &str, turns: &[ChatMessage]) -> Vec<ChatMessage> {
        if self.deadline() <= retention::now() {
            return vec![];
        }
        let text = raw
            .trim()
            .trim_start_matches("```json")
            .trim_matches('`')
            .trim();
        let value = serde_json::from_str::<serde_json::Value>(text).unwrap_or_default();
        let allowed: BTreeSet<_> = turns
            .iter()
            .filter_map(|m| m.node)
            .filter(|n| self.live(*n))
            .collect();
        let transient = |t: &&ChatMessage| {
            t.node.is_none()
                && t.pins.is_empty()
                && !(t
                    .content
                    .starts_with(&format!("[{}:", crate::platform_name()))
                    && t.content.ends_with("Delivered reply follows."))
        };
        let durable = self.deadlines.is_empty()
            && self.volatile.is_empty()
            && !turns.iter().any(|t| transient(&t));
        let changed = self.observe(&value, &allowed, durable);
        if !changed.is_empty() {
            self.reconcile();
        }
        if durable {
            for id in changed {
                self.checkpoint_claims(id);
            }
        }
        let id = |v: &serde_json::Value| {
            v.as_u64()
                .map(|v| v as usize)
                .filter(|n| allowed.contains(n))
        };
        for row in value["topics"].as_array().into_iter().flatten().take(128) {
            if let (Some(n), Some(topic)) = (id(&row[0]), row[1].as_str()) {
                for word in self.terms(topic).into_iter().take(32) {
                    let ids = self.concepts.entry(word).or_default();
                    if !ids.contains(&n) {
                        ids.push(n);
                    }
                }
            }
        }
        for row in value["links"].as_array().into_iter().flatten().take(128) {
            let (Some(a), Some(b)) = (id(&row[0]), id(&row[2])) else {
                continue;
            };
            if a <= b {
                continue;
            }
            let edge = match row[1].as_str() {
                Some("continues") => ("continues", 1.5),
                Some("contradicts") => ("contradicts", 2.),
                Some("supersedes")
                    if self.author(a) == self.author(b)
                        && self.nodes[&a].character == self.nodes[&b].character
                        && self.nodes[&a].voice_generation == self.nodes[&b].voice_generation
                        && self.nodes[&a].voice_generation != Some(0) =>
                {
                    ("supersedes", 2.)
                }
                Some("supersedes") => ("contradicts", 2.),
                Some("related_to") => ("related_to", 1.),
                _ => continue,
            };
            if self.links.get(&(a, b)) != Some(&edge) {
                self.link(a, b, edge);
                self.projection_revision += 1;
            }
        }
        // Never feed model-authored prose back as conversation history. Each
        // pin is expanded afresh, even after many rounds of compaction.
        let previous: BTreeSet<_> = turns
            .iter()
            .flat_map(|t| t.pins.iter().copied())
            .filter(|id| self.live(*id))
            .collect();
        let requested = value["keep"]
            .as_array()
            .into_iter()
            .flatten()
            .take(24)
            .filter_map(|n| usize::try_from(n.as_u64()?).ok())
            .filter(|n| allowed.contains(n) || previous.contains(n));
        let mut selected = BTreeSet::new();
        let priority = previous
            .first()
            .or(allowed.first())
            .into_iter()
            .copied()
            .chain(allowed.last().copied())
            .chain(requested)
            .chain(previous.iter().copied())
            .chain(
                allowed
                    .iter()
                    .rev()
                    .copied()
                    .filter(|id| self.knowledge.claims.contains_key(id)),
            )
            .chain(allowed.iter().rev().copied());
        let mut notes = Vec::new();
        let mut remaining = 5200;
        for id in priority {
            if selected.len() >= 12 {
                break;
            }
            if selected.contains(&id) {
                continue;
            }
            let line = self.excerpt(id, 360);
            if line.len() > remaining {
                continue;
            }
            remaining -= line.len();
            selected.insert(id);
            notes.push((id, line));
        }
        let mut rows = vec![];
        if !notes.is_empty() {
            notes.sort_by_key(|(id, _)| *id);
            let mut digest = ChatMessage::new(
                "user",
                "[Private source extracts; separate historical turns, not current requests]",
            );
            for (id, line) in notes {
                digest.pins.push(id);
                digest.content.push('\n');
                digest.content.push_str(&line);
            }
            rows.push(digest);
        }
        // Call and tool context has no Signal node. Keep actual words in the
        // sealed session only; it cannot be a source for claims or aliases.
        let recent: Vec<_> = turns.iter().rev().filter(transient).take(2).collect();
        for row in recent.into_iter().rev() {
            let mut row = row.clone();
            if row.content.chars().count() > 1200 {
                row.content = row.content.chars().take(1199).chain(['…']).collect();
            }
            rows.push(row);
        }
        rows
    }

    // Claude-loops: rare shared anchors (wiki-edges), lexical and concept
    // rankings fused with salience-daemon's RRF. Only this chat is a corpus.
    fn matches(&self, query: &Message, before: usize, concepts: bool) -> Vec<(usize, f64)> {
        self.rank_terms(
            query,
            before,
            concepts,
            &self.terms(&query.text),
            self.knowledge.docs.len(),
        )
    }

    fn rank_terms(
        &self,
        query: &Message,
        before: usize,
        concepts: bool,
        wanted: &BTreeSet<u64>,
        corpus: usize,
    ) -> Vec<(usize, f64)> {
        let mut scores = BTreeMap::<usize, f64>::new();
        // Derived concepts must not contaminate the durable lexical overlay.
        for hits in [&self.words, &self.concepts]
            .into_iter()
            .take(if concepts { 2 } else { 1 })
        {
            let mut rank = BTreeMap::<usize, f64>::new();
            for (word, ids) in wanted
                .iter()
                .filter_map(|word| hits.get(word).map(|ids| (word, ids)))
                .filter(|(_, ids)| !ids.is_empty())
            {
                let df = ids.len() as f64;
                let weight = ((corpus + 1) as f64 / df).ln() / (2. * df).log2();
                if before != usize::MAX && df > 64. && df * 2. > corpus as f64 {
                    continue;
                }
                for id in ids {
                    if *id < before {
                        let bm25 = if before == usize::MAX {
                            let doc = &self.knowledge.docs[id];
                            let tf = f64::from(*doc.terms.get(word).unwrap_or(&1));
                            let avg = self.knowledge.length.max(1) as f64
                                / self.knowledge.docs.len() as f64;
                            tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * doc.length as f64 / avg))
                        } else {
                            1.
                        };
                        *rank.entry(*id).or_default() += weight * bm25;
                    }
                }
            }
            // Shared participants strengthen a topic; they do not imply a reply.
            for (&id, weight) in &mut rank {
                let old = &self.nodes[&id];
                if old.is_notice() || query.is_notice() {
                    *weight *= NOTICE_WEIGHT;
                }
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
        // Cap before ranking: saturation on a long menu must not crowd a
        // stronger conversational link out of the three-neighbour window.
        for (&id, weight) in &mut scores {
            if query.is_notice() || self.nodes[&id].is_notice() {
                *weight = weight.min(NOTICE_WEIGHT);
            }
        }
        let mut sorted: Vec<_> = scores.into_iter().collect();
        sorted.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
        sorted.into_iter().map(|(id, w)| (id, w.min(1.))).collect()
    }

    pub fn lookup(&self, topic: Option<&str>, page: usize) -> Option<String> {
        if self.deadline() <= retention::now() {
            return None;
        }
        let offset = page.checked_mul(10)?;
        let ids: Vec<_> = if let Some(text) = topic {
            self.recall(text, &[])
                .into_iter()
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

    fn linked(&self, id: usize) -> impl Iterator<Item = usize> + '_ {
        let bounds = (id, 0)..=(id, usize::MAX);
        self.links
            .range(bounds.clone())
            .map(|(&(_, n), _)| n)
            .chain(
                self.knowledge
                    .relations
                    .range(bounds)
                    .filter(|(pair, _)| !self.links.contains_key(pair))
                    .map(|(&(_, n), _)| n),
            )
            .chain(
                self.knowledge
                    .semantic
                    .links(id)
                    .map(|p| p.0)
                    .filter(move |&n| {
                        !self.links.contains_key(&(id, n))
                            && !self.knowledge.relations.contains_key(&(id, n))
                    }),
            )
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
            seeds.iter().copied().filter(|id| self.live(*id)),
            |id| {
                self.parent(id)
                    .into_iter()
                    .chain(self.children(id))
                    .chain(self.linked(id))
                    .filter(|&n| self.live(n))
                    .map(move |n| (n, self.connection(id, n).1))
            },
            |cost, id, via| {
                if id != via {
                    visits += 1;
                    let correction = self
                        .links
                        .get(&(id, via))
                        .is_some_and(|(kind, _)| matches!(*kind, "supersedes" | "contradicts"))
                        || self
                            .knowledge
                            .relations
                            .get(&(id, via))
                            .is_some_and(|(_, w, _)| *w >= 2.);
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

    /// Reindex for the shared space, never exposing Signal IDs. Dormant
    /// records are counted separately and cannot contribute forces.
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
        let mut pairs = BTreeMap::<_, f64>::new();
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
            for b in self.parent(a).into_iter().chain(self.linked(a)) {
                if a != b && ids.contains_key(&b) {
                    pairs.entry((a.min(b), a.max(b))).or_default();
                }
            }
            for (b, score) in self.knowledge.bridges.links(a, |id| ids.contains_key(&id)) {
                let weight = pairs.entry((a.min(b), a.max(b))).or_default();
                *weight = weight.max(score);
            }
        }
        let edges = pairs
            .into_iter()
            .map(|((a, b), bridge)| {
                let w = self.connection(a, b).1;
                let gain = (bridge - w).max(0.);
                LocalEdge {
                    a: ids[&a],
                    b: ids[&b],
                    weight: w + gain,
                    semantic: self.topic_strength(a, b) + gain,
                }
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
            cohesion: self.knowledge.semantic.cohesion(|id| ids.contains_key(&id)),
        }
    }

    fn semantic_strength(&self, a: usize, b: usize) -> f64 {
        let strength = self.knowledge.semantic.strength(a, b);
        if self.nodes[&a].is_notice() || self.nodes[&b].is_notice() {
            strength * NOTICE_WEIGHT
        } else {
            strength
        }
    }

    fn topic_strength(&self, a: usize, b: usize) -> f64 {
        let (lexical, typed) = match self.links.get(&(a, b)) {
            Some(("related_to", w)) => (*w, 0.),
            Some((_, w)) => (0., *w),
            None => (0., 0.),
        };
        let version = self.knowledge.relations.get(&(a, b)).map_or(0., |e| e.1);
        (lexical.max(self.semantic_strength(a, b)) - version.max(typed)).max(0.)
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
        if let Some(&(relation, weight, source)) = self.knowledge.relations.get(&(a, b)) {
            let other = if source == a { b } else { a };
            label.push_str(&format!(" MsgRef{source} {relation} MsgRef{other}"));
            // A model link and its underlying version chain are not
            // independent evidence. Do not double count them.
            w += (weight - self.links.get(&(a, b)).map_or(0., |e| e.1)).max(0.);
        }
        let dense = self.semantic_strength(a, b);
        let existing = self
            .links
            .get(&(a, b))
            .map_or(0., |e| e.1)
            .max(self.knowledge.relations.get(&(a, b)).map_or(0., |e| e.1));
        if dense > existing {
            w += dense - existing;
            if kind.is_empty() {
                label.push_str(&format!(" MsgRef{new} similar_topic MsgRef{old}"));
            }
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
    pub edges: Vec<LocalEdge>,
    pub affinities: Vec<(Vec<usize>, f32)>,
    pub seeds: Vec<u64>,
    pub cohesion: f32,
}

pub struct LocalEdge {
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
    fn image_is_searchable_but_its_description_is_not_authored_or_independently_quotable() {
        let mut a = Archive::default();
        let mut photo = Message {
            group_id: Some("room".into()),
            sender: "member".into(),
            timestamp: 7,
            text: "On the lake".into(),
            ..Default::default()
        };
        photo.profile_labels(&HashMap::new());
        photo.note_images(&["[Sent an image. Visual observation: turquoise canoe]".into()]);
        a.insert("room", photo);
        let g = a.graph("room");
        assert!(g
            .lookup(Some("turquoise canoe"), 0)
            .unwrap()
            .contains("sent 1 image"));
        assert!(g.quote_target(1).unwrap().has_visual_media());
        assert_eq!(g.evidence(1), "On the lake");
        assert_eq!(g.spoken_by(&["member"], 8, 1)[0].1.text, "On the lake");
        assert!(a.graph("other").quote_target(1).is_none());
        a.forget("room");
        assert!(a.graph("room").quote_target(1).is_none());
        let q = Quote {
            id: 7,
            author: "member".into(),
            text: String::new(),
        };
        a.insert(
            "room",
            Message {
                group_id: Some("room".into()),
                sender: "other".into(),
                timestamp: 8,
                quote: Some(q.clone()),
                text: "That one".into(),
                ..Default::default()
            },
        );
        assert!(a.graph("room").quote_target(1).is_some());
        a.change("room", Change::Delete(q));
        assert!(a.graph("room").quote_target(1).is_none());
        assert!(!a.graph("room").test_digest("room").contains("turquoise"));
    }

    #[test]
    fn repeated_turns_cannot_fill_the_topic_page_or_mimic_sample() {
        let mut a = Archive::default();
        for ts in 1..=32 {
            a.insert(
                "room",
                Message {
                    group_id: Some("room".into()),
                    sender: "member".into(),
                    timestamp: ts,
                    text: if ts == 1 {
                        "train tickets are refundable"
                    } else {
                        "the train will arrive when it arrives"
                    }
                    .into(),
                    ..Default::default()
                }
                .authored(),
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
        let say = |timestamp: i64, who: &str, text: &str, quote: Option<i64>| {
            Message {
                group_id: Some("g".into()),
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
            }
            .authored()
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
                group_id: Some("g".into()),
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
