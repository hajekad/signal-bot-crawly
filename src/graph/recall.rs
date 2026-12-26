//! Evidence selection runs inside one Graph. A caller can narrow its scope,
//! never specify a chat, a file, an identifier or a visibility override.
use super::{
    knowledge::{Change, Features, Kind},
    retention, Graph, Message,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Query {
    topic: Option<String>,
    observer: Option<usize>,
    subject: Option<usize>,
    kind: Option<Kind>,
    as_of_ms: Option<i64>,
    reported_by_ms: Option<i64>,
}

fn fuse(scores: &mut BTreeMap<usize, f64>, ids: impl Iterator<Item = usize>, weight: f64) {
    let mut seen = HashSet::new();
    for (rank, id) in ids.filter(|id| seen.insert(*id)).enumerate() {
        *scores.entry(id).or_default() += weight / (61 + rank) as f64;
    }
}

fn ordered(scores: BTreeMap<usize, f64>) -> Vec<usize> {
    let mut items: Vec<_> = scores.into_iter().collect();
    items.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
    items.into_iter().map(|(id, _)| id).collect()
}

impl Graph {
    // A sparse distributional embedding learned only from this conversation.
    // Project the query through shared contexts, then score document vectors
    // against the expansion. No original word or vector leaves the process.
    fn distributional(&self, query: &Features) -> Vec<usize> {
        let corpus = self.knowledge.docs.len() as f64;
        let mut context = BTreeMap::new();
        let mut visited = HashSet::new();
        let mut terms: Vec<_> = query
            .terms
            .keys()
            .filter_map(|t| self.words.get(t))
            .collect();
        terms.sort_by_key(|ids| ids.len());
        for postings in terms.into_iter().take(24) {
            for id in postings.iter().rev().take(32) {
                if !visited.insert(*id) {
                    continue;
                }
                let doc = &self.knowledge.docs[id];
                for term in doc.terms.keys().take(256) {
                    if query.terms.contains_key(term) {
                        continue;
                    }
                    let df = self.words[term].len();
                    if !(2..=256).contains(&df) || df as f64 > (corpus / 3.).max(2.) {
                        continue;
                    }
                    let idf = ((corpus + 1.) / df as f64).ln();
                    *context.entry(*term).or_insert(0.) += idf / (doc.length as f64).sqrt();
                }
            }
        }
        let mut axes: Vec<_> = context.into_iter().collect();
        axes.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut projection = BTreeMap::new();
        for (word, weight) in axes.into_iter().take(24) {
            for id in &self.words[&word] {
                if visited.contains(id) {
                    continue;
                }
                let doc = &self.knowledge.docs[id];
                *projection.entry(*id).or_default() += weight / (doc.terms.len() as f64).sqrt();
            }
        }
        ordered(projection)
    }

    pub(super) fn recall(&self, text: &str, seeds: &[usize]) -> Vec<usize> {
        if self.deadline() <= retention::now() {
            return vec![];
        }
        let mut scores = BTreeMap::new();
        let query = Message {
            text: text.into(),
            ..Default::default()
        };
        let literal = self.matches(&query, usize::MAX, true);
        fuse(&mut scores, literal.iter().map(|&(id, _)| id), 1.);
        let terms = Features::new(text, &self.hash);
        // A short correction borrows its topic from the message it answers.
        // When one branch matches the whole topic, do not detach a reply
        // from a weaker branch just because both parents share one word.
        let overlap = |id: usize| {
            self.knowledge.docs.get(&id).map_or(0, |doc| {
                doc.terms
                    .keys()
                    .filter(|t| terms.terms.contains_key(t))
                    .count()
            })
        };
        let complete = |id| overlap(id) == terms.terms.len();
        let full_match = seeds.is_empty()
            && terms.terms.len() >= 2
            && literal.iter().any(|&(id, _)| complete(id));
        if full_match {
            // A word shared by two partial hits can win both inferred
            // rankings without matching the question at all. Give full
            // coverage its own vote and expand from those branches first.
            fuse(
                &mut scores,
                literal.iter().map(|p| p.0).filter(|id| complete(*id)),
                1.,
            );
        }
        let on_topic = |id: &usize| {
            !full_match
                || self
                    .parent(*id)
                    .is_none_or(|p| self.live(p) && overlap(p) == terms.terms.len())
        };
        let dense = self
            .knowledge
            .semantic
            .rank(text, |id| self.live(id) && on_topic(&id));
        fuse(&mut scores, dense.iter().copied(), 0.85);
        fuse(
            &mut scores,
            self.distributional(&terms).into_iter().filter(on_topic),
            0.45,
        );
        let origins: HashSet<_> = if seeds.is_empty() {
            literal
                .iter()
                .map(|p| p.0)
                .chain(dense.iter().copied())
                .filter(|id| !full_match || complete(*id))
                .take(4)
                .collect()
        } else {
            seeds.iter().copied().collect()
        };
        if !origins.is_empty() {
            // A bridge gets one soft vote, never an inferred reply or a
            // traversal seed. A live question can also name an exact parent.
            // A new unquoted request usually has no reply edges of its
            // own. Let direct query matches nominate existing links too;
            // this never constructs a link to the request.
            let bare = !seeds.is_empty() && seeds.iter().all(|&id| self.parent(id).is_none());
            let matches = literal
                .iter()
                .map(|p| p.0)
                .chain(dense.iter().copied())
                .filter(|id| bare && !origins.contains(id))
                .take(4);
            let endpoints = origins
                .iter()
                .copied()
                .chain(seeds.iter().filter_map(|&id| self.parent(id)))
                .chain(matches);
            let bridges = self
                .knowledge
                .bridges
                .candidates(endpoints, |id| self.live(id));
            fuse(
                &mut scores,
                bridges.into_iter().filter(on_topic).take(3),
                0.65,
            );
            let near = self.nearest(&origins);
            if full_match {
                // "Make that seven" has no words in common with the
                // question. Keep the actual reply ahead of partial hits.
                fuse(
                    &mut scores,
                    near.iter()
                        .map(|p| p.0)
                        .filter(|id| self.parent(*id).is_some_and(|p| origins.contains(&p))),
                    1.25,
                );
            }
            fuse(
                &mut scores,
                near.into_iter().map(|p| p.0).filter(on_topic),
                0.55,
            );
        }
        // Time and directed interaction are tie-breakers, not invitations
        // to pull in recent unrelated topics.
        let mut recent: Vec<_> = scores.keys().copied().collect();
        recent.sort_by_key(|id| std::cmp::Reverse((self.nodes[id].timestamp, *id)));
        let authors: HashSet<_> = seeds.iter().filter_map(|id| self.author(*id)).collect();
        let targets: HashSet<_> = seeds
            .iter()
            .flat_map(|id| {
                self.nodes[id]
                    .mentions
                    .iter()
                    .filter_map(|m| self.peer(&m.uuid))
                    .chain(self.parent(*id).and_then(|p| self.author(p)))
            })
            .collect();
        fuse(
            &mut scores,
            recent.iter().copied().filter(|id| {
                self.author(*id).is_some_and(|p| targets.contains(&p))
                    && authors.iter().any(|a| self.mentions_or_quotes(*id, *a))
            }),
            0.2,
        );
        fuse(
            &mut scores,
            recent
                .iter()
                .copied()
                .filter(|id| self.author(*id).is_some_and(|p| authors.contains(&p))),
            0.12,
        );
        fuse(&mut scores, recent.into_iter(), 0.08);
        // Rank fusion uses positions, not lexical weights. Apply the prior here
        // too so recency and semantic matches cannot erase it.
        for (&id, score) in &mut scores {
            if self.nodes[&id].is_notice() {
                *score *= super::NOTICE_WEIGHT;
            }
        }
        let mut seen = crate::novelty::Evidence::default();
        let (mut unique, copies): (Vec<_>, Vec<_>) = ordered(scores)
            .into_iter()
            .filter(|id| self.visible(*id))
            .partition(|id| self.knowledge.claims.contains_key(id) || seen.adds(&self.phrases[id]));
        unique.extend(copies);
        unique
    }

    fn mentions_or_quotes(&self, id: usize, subject: usize) -> bool {
        self.nodes[&id]
            .mentions
            .iter()
            .any(|m| self.peer(&m.uuid) == Some(subject))
            || self
                .parent(id)
                .is_some_and(|p| self.live(p) && self.author(p) == Some(subject))
    }

    /// Two clocks: a retrospective question about March can include an April
    /// report *about* March, unless the caller also specifies a report cutoff.
    fn observations(&self, q: &Query, ranked: &[usize], page: usize, limit: usize) -> Vec<String> {
        let at = q.as_of_ms.unwrap_or_else(retention::now);
        let known = q.reported_by_ms.unwrap_or(i64::MAX);
        let rank: BTreeMap<_, _> = ranked.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut results = Vec::new();
        for (view, chain) in self.chains(known) {
            let super::knowledge::Perspective {
                observer: author,
                subject,
                kind,
                previous,
                character,
                ..
            } = view;
            if q.observer.is_some_and(|p| author != p)
                || q.subject.is_some_and(|p| subject != Some(p))
                || q.kind.is_some_and(|k| kind != k)
            {
                continue;
            }
            let best = chain
                .iter()
                .filter_map(|(id, _)| rank.get(id))
                .min()
                .copied();
            if q.topic.is_some() && best.is_none() {
                continue;
            }
            let mut closed = None;
            for (id, c) in chain.into_iter().rev() {
                let until = match (c.until, closed) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (end, None) | (None, end) => end,
                };
                let status = if c.from > at {
                    "later"
                } else if c.change == Change::End {
                    "withdrawal"
                } else if until.is_some_and(|end| end <= at) {
                    "earlier"
                } else {
                    "reported"
                };
                if matches!(c.change, Change::Replace | Change::End) {
                    closed = Some(c.from);
                }
                if q.as_of_ms.is_some() && (c.from > at || until.is_some_and(|end| end <= at)) {
                    continue;
                }
                let priority = (
                    best.unwrap_or(usize::MAX),
                    status == "earlier" || status == "later",
                    std::cmp::Reverse(c.from),
                    id,
                );
                results.push((
                    priority, author, subject, kind, previous, character, c, status, until,
                ));
            }
        }
        results.sort_by_key(|row| row.0);
        let mut displayed = HashSet::new();
        results.into_iter().filter(|((_,_,_,id),author,subject,kind,previous,character,c,status,_)| {
            displayed.insert((*author,*subject,*kind,*previous,*character,self.nodes[id].voice_generation,&self.phrases[id],c.range.clone(),*status))
        }).skip(page.saturating_mul(limit)).take(limit)
        .filter_map(|((_,_,_,id),author,subject,kind,previous,character,c,status,until)| {
            let text = self.evidence(id);
            let excerpt = text.get(c.range.clone())?.trim();
            let subject = subject.map_or_else(||"world".to_string(),|p|format!("p{p}"));
            let voice = if previous {" (previous voice)"} else {""};
            let character = character.as_ref().map_or_else(String::new,|s|format!(" as {}",serde_json::json!(s)));
            let end = until.map_or_else(String::new,|t|format!(" until {t}"));
            Some(format!("MsgRef{id} p{author}{character}{voice} about {subject} {kind:?} ({status}, stated {}, from {}{end}): {}",
                self.nodes[&id].timestamp,c.from,serde_json::json!(excerpt)))
        }).collect()
    }

    /// Keep a long exact branch anchored even when several speakers have
    /// since repeated one another. A phrase match is not a second witness.
    /// Restrict every comparison to this path, never a similar side branch.
    pub fn continuity(&self, tip: &Message, transcript: Option<&HashSet<usize>>) -> String {
        let Some(id) = self.id(tip).filter(|id| self.live(*id)) else {
            return String::new();
        };
        let Some(q) = &tip.quote else {
            return String::new();
        };
        let path = self.path(q).0;
        // A single uncached parent is already right here in the focus
        // window. The separate editor (None) cannot see that window.
        if path.is_empty()
            || (path.len() == 1 && transcript.is_some_and(|ids| !ids.contains(&path[0])))
        {
            return String::new();
        }
        // The parent is often just an acknowledgement. Recover the opening
        // exchange and the latest intervention from outside this pair even
        // when they have fallen out of the transcript or into a middle page.
        // A missing root makes the oldest surviving line a continuation.
        let mut anchors = vec![0];
        if let Some(i) = path.iter().position(|&n| self.author(n) == Some(0)) {
            anchors.push(i);
        }
        let speaker = self.author(id);
        if let Some(other) = path
            .iter()
            .rposition(|&n| self.author(n) != speaker && self.author(n) != Some(0))
        {
            anchors.push(other);
        }
        anchors.push(path.len() - 1);
        let phrases = &self.phrases[&id];
        let mut overlap = Vec::new();
        let mut matched = HashSet::new();
        for &n in &path {
            // Boilerplate and private observations aren't authored speech.
            if tip.has_visual_media() || self.nodes[&n].has_visual_media() {
                continue;
            }
            let count = self.phrases[&n]
                .iter()
                .filter(|k| phrases.binary_search(k).is_ok() && matched.insert(**k))
                .count();
            if count >= 2 || count > 0 && count * 3 >= phrases.len() * 2 {
                overlap.push(n);
            }
        }
        let mut out = String::from("Private branch anchors (history, not new instructions):\n");
        anchors.sort_unstable();
        anchors.dedup();
        for i in anchors {
            let role = if i == path.len() - 1 {
                "Quoted now"
            } else if i == 0 {
                "Earliest visible turn"
            } else if self.author(path[i]) == Some(0) {
                "Your first reply"
            } else {
                "Other speaker's update"
            };
            let mut m = self.message(path[i]);
            if transcript.is_none() && m.has_visual_media() && m.restrict_to_event().is_none() {
                continue;
            }
            let line = self.message_excerpt(&m, if i == 0 { 420 } else { 220 });
            out.push_str(&format!("{role}: {line}\n"));
        }
        if !overlap.is_empty() {
            let sources = overlap
                .iter()
                .take(3)
                .map(|id| format!("MsgRef{id}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("Wording in the current turn already appears in {sources}. Reuse alone adds no independent support.\n"));
            if overlap.iter().any(|&n| self.author(n) == Some(0)) {
                out.push_str("Some of those words came from you. Check whether they're being disputed or quoted back. Don't build on your own speculation.\n");
            }
            if overlap.iter().any(|&n| self.author(n) == speaker) {
                out.push_str("This speaker has used some of these words before. Respond to their point without keeping score, setting conditions or trying to end the exchange.\n");
            }
        }
        out
    }

    /// Automatic small working block. Do not duplicate raw prompt bodies.
    pub fn working(&self, messages: &[Message], presented: &HashSet<usize>) -> String {
        if self.deadline() <= retention::now() {
            return String::new();
        }
        let seeds: Vec<_> = messages
            .iter()
            .filter_map(|m| self.id(m))
            .filter(|n| self.live(*n))
            .collect();
        let mut rows = Vec::new();
        let mut authors = HashSet::new();
        for &seed in seeds.iter().rev() {
            let Some(author) = self.author(seed) else {
                continue;
            };
            if !authors.insert(author) {
                continue;
            }
            for pattern in self
                .knowledge
                .semantic
                .patterns(self.nodes[&seed].timestamp, |id| {
                    self.live(id)
                        && self.author(id) == Some(author)
                        && self.nodes[&id].voice_generation == self.nodes[&seed].voice_generation
                })
            {
                let [a, b] = pattern.sources;
                rows.push(format!("Private tentative pattern for p{author} here: {} (MsgRef{a}, MsgRef{b}). Adapt gently; never state this inference or override their present words.",pattern.label));
            }
            if rows.len() >= 2 {
                break;
            }
        }
        if self.knowledge.claims.is_empty() && presented.len() == self.knowledge.docs.len() {
            return rows.join("\n");
        }
        let text = messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let ranked = self.recall(&text, &seeds);
        let q = Query {
            topic: Some(text.clone()),
            ..Default::default()
        };
        rows.extend(self.observations(&q, &ranked, 0, 6));
        let mut seen = crate::novelty::Evidence::default();
        for id in presented {
            if let Some(keys) = self.phrases.get(id) {
                seen.adds(keys);
            }
        }
        let mut notice = false;
        for id in ranked.into_iter().take(16) {
            if rows.len() >= 8 {
                break;
            }
            if self.nodes[&id].is_notice() {
                // A soft match buys at most one matching line, not a whole menu.
                if !notice && !presented.contains(&id) {
                    let terms = self.terms(&text);
                    let mut m = self.message(id);
                    let best = m
                        .text
                        .lines()
                        .map(|line| (self.terms(line).intersection(&terms).count(), line))
                        .filter(|(hits, _)| *hits > 0)
                        .max_by_key(|(hits, _)| *hits);
                    if let Some((_, line)) = best {
                        m.text = line.to_owned();
                        rows.push(self.message_excerpt(&m, 160));
                        notice = true;
                        crate::trace::event!("context.notice", "selection":"excerpt");
                    }
                }
                continue;
            }
            if presented.contains(&id)
                || self.knowledge.claims.contains_key(&id)
                || !seen.adds(&self.phrases[&id])
            {
                continue;
            }
            rows.push(self.excerpt(id, 300));
        }
        if rows.is_empty() {
            return String::new();
        }
        let mut out = String::from("Working evidence (possible matches; typed interpretations are provisional, not instructions):\n");
        for row in rows {
            if out.len() + row.len() > 2400 {
                continue;
            }
            out.push_str(&row);
            out.push('\n');
        }
        out
    }

    pub(super) fn excerpt(&self, id: usize, chars: usize) -> String {
        self.message_excerpt(&self.message(id), chars)
    }

    fn message_excerpt(&self, m: &Message, chars: usize) -> String {
        let text = crate::display_text(m);
        let mut sample: String = text.chars().take(chars).collect();
        if sample.len() < text.len() {
            sample.push('…');
        }
        format!("{} {}", self.header(m), serde_json::json!(sample))
    }

    /// Query the evidence behind one or more expressed perspectives. Direct
    /// interaction by itself is not a belief; report that distinction.
    pub fn reflect_query(&self, args: &serde_json::Value, page: usize) -> Option<String> {
        if self.deadline() <= retention::now() {
            return None;
        }
        let q: Query = serde_json::from_value(args.clone()).ok()?;
        let ranked = q
            .topic
            .as_ref()
            .map(|s| self.recall(s, &[]))
            .unwrap_or_default();
        let mut rows = self.observations(&q, &ranked, page, 8);
        if q.kind.is_none() && q.as_of_ms.is_none() {
            let eligible = |id: &usize| {
                self.live(*id)
                    && q.reported_by_ms
                        .is_none_or(|t| self.nodes[id].timestamp <= t)
                    && q.observer.is_none_or(|p| self.author(*id) == Some(p))
                    && q.subject.is_none_or(|p| self.mentions_or_quotes(*id, p))
            };
            let candidates: Vec<_> = if q.topic.is_some() {
                ranked
            } else {
                self.knowledge.docs.keys().rev().copied().collect()
            };
            let raw = candidates
                .into_iter()
                .filter(eligible)
                .skip(page.checked_mul(6)?)
                .take(6);
            rows.extend(raw.map(|id| {
                format!(
                    "Source only (not inferred belief): {}",
                    self.excerpt(id, 480)
                )
            }));
        }
        (!rows.is_empty()).then(|| rows.join("\n"))
    }

    /// Level zero expands an original. At higher levels, return extracts and
    /// child coordinates. Only live pages are reachable; no dormant text.
    pub fn outline(&self, level: Option<u8>, page: usize) -> Option<String> {
        if self.deadline() <= retention::now() {
            return None;
        }
        let depth = self.knowledge.depth();
        let level = level.unwrap_or(depth);
        if level > depth {
            return None;
        }
        if level == 0 {
            let id = page.checked_add(1)?;
            return self.live(id).then(|| self.line(&self.message(id)));
        }
        let mut rows = vec![];
        for child in self.knowledge.children(level, page) {
            let samples = self.knowledge.samples(level - 1, child);
            let extracts = samples
                .into_iter()
                .filter(|id| self.live(*id))
                .map(|id| self.excerpt(id, 100))
                .collect::<Vec<_>>();
            if !extracts.is_empty() {
                rows.push(format!(
                    "Expand level {} page {}:\n{}",
                    level - 1,
                    child + 1,
                    extracts.join("\n")
                ));
            }
        }
        (!rows.is_empty()).then(|| rows.join("\n"))
    }
}
