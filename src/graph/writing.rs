//! Select a voice from one speaker's originals, not from other people's
//! descriptions of them. The graph suggests which originals to open.
use super::{identity, retention, Graph, HashSet, Message};
use crate::mimic;
use std::hash::BuildHasher;

impl Graph {
    /// A locally generated delivery, a private relay or a legacy record
    /// without a caption boundary cannot unlock a forgotten branch here.
    fn writing_scope(&self, now: i64) -> Vec<usize> {
        self.scoped(|id, m| {
            m.original.is_some()
                && m.voice_generation.is_none()
                && !self.session_deliveries.contains(&id)
                && retention::deadline(m) > now
        })
    }

    /// A forgotten line is usable only as long as a live, eligible path
    /// reaches it. For overlapping restorations prefer the longest-lived
    /// path. Only quote metadata is needed, never a bridge's body.
    pub fn writing_deadline(&self, ids: &[usize]) -> Option<i64> {
        let scope = self.writing_scope(retention::now());
        let mut until = i64::MAX;
        for &id in ids {
            scope.binary_search(&id).ok()?;
            let deadline = retention::deadline(&self.nodes[&id]);
            if id > self.policy.boundary {
                until = until.min(deadline);
                continue;
            }
            let mut longest = None::<i64>;
            let mut visited = HashSet::new();
            let mut pending = vec![(id, deadline)];
            while let Some((tip, end)) = pending.pop() {
                if tip > self.policy.boundary {
                    longest = Some(longest.map_or(end, |old| old.max(end)));
                    if end == deadline {
                        break;
                    }
                } else if visited.insert(tip) {
                    for child in self.children(tip) {
                        if scope.binary_search(&child).is_ok() {
                            pending
                                .push((child, end.min(retention::deadline(&self.nodes[&child]))));
                        }
                    }
                }
            }
            until = until.min(longest?);
        }
        Some(until)
    }

    /// Sampling and commit must compare the same projection. Keep the sealed
    /// original intact for revocation, including its exact caption boundary.
    pub fn writing(&self, id: usize) -> Option<Message> {
        if !self.live(id) || self.session_deliveries.contains(&id) {
            return None;
        }
        let mut m = self.message(id);
        m.restrict_to_original()?;
        (!m.text
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{fffc}')
            .is_empty())
        .then_some(m)
    }

    /// Rebuild the summary pyramid over the eligible speaker alone. Filtering
    /// a room-wide outline afterwards can lose an infrequent speaker entirely.
    fn writing_order(&self, ids: &[usize], scope: &[usize], now: i64) -> Vec<usize> {
        use super::knowledge::{Change, FAN};
        let newest = ids.iter().rev().copied();
        let mut order = Vec::new();
        order.extend(newest.clone().take(4));

        // Give corrections and independently corroborated preferences an
        // early slot. Neither a claim nor the inferred pattern enters a card.
        order.extend(
            newest
                .clone()
                .filter(|id| {
                    self.knowledge.claims.get(id).is_some_and(|claims| {
                        claims
                            .iter()
                            .any(|c| matches!(c.change, Change::End | Change::Replace))
                    })
                })
                .take(6),
        );
        for pattern in self
            .knowledge
            .semantic
            .patterns(now, |id| ids.binary_search(&id).is_ok())
        {
            order.extend(pattern.sources);
        }

        // Include exchanges with different partners. Only Signal can tell
        // us who a reply answered. No adjacent or inferred parent.
        let mut partners = HashSet::new();
        order.extend(
            newest
                .clone()
                .filter(|&id| {
                    self.parent(id).is_some_and(|p| {
                        scope.binary_search(&p).is_ok()
                            && partners.insert(identity(&self.nodes[&p]))
                    })
                })
                .take(8),
        );

        // Each page preserves endpoints and chooses complementary vocabulary
        // and meanings via the local encoder. Never rank by appended notes:
        // captions still participate in the time-stratified pass below.
        let mut page: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| {
                self.nodes[id]
                    .original
                    .as_ref()
                    .is_some_and(|o| o.bytes == self.sizes[id])
            })
            .collect();
        while page.len() > FAN {
            page = page
                .chunks(FAN)
                .flat_map(|chunk| self.knowledge.representatives(chunk.to_vec()))
                .collect();
        }
        order.extend(page);
        // Round-robin across the speaker's history, newest in each stratum
        // first. An active last conversation cannot consume the entire budget.
        let width = ids.len().div_ceil(FAN);
        for offset in 0..width {
            order.extend(newest.clone().skip(offset).step_by(width));
        }
        order
    }

    /// Return the exact evidence the builder will see, in Signal time order.
    /// Count authored lines only. A quoted peer is context, never a sample.
    pub fn spoken_by(
        &self,
        who: &[&str],
        now: i64,
        limit: usize,
    ) -> Vec<(Option<Message>, Message)> {
        let scope = self.writing_scope(now);
        let ids: Vec<_> = scope
            .iter()
            .copied()
            .filter(|id| {
                let m = &self.nodes[id];
                who.contains(&identity(m)) && m.original.as_ref().is_some_and(|o| o.bytes > 0)
            })
            .collect();
        let mut said = Vec::new();
        let mut opened = HashSet::new();
        let mut seen = HashSet::new();
        let mut room = mimic::MAX_SAMPLE_BYTES;
        for id in self.writing_order(&ids, &scope, now) {
            if said.len() >= limit || room < "{\"wrote\":\"x\"}\n".len() {
                break;
            }
            if !opened.insert(id) {
                continue;
            }
            let Some(m) = self.writing(id) else { continue };
            let key = m
                .text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            if !seen.insert(self.hash.hash_one(key)) {
                continue;
            }
            let parent = self
                .parent(id)
                .filter(|p| scope.binary_search(p).is_ok())
                .and_then(|p| self.writing(p));
            let bytes = mimic::row(parent.as_ref(), &m).len();
            if bytes <= room {
                room -= bytes;
                said.push((parent, m));
            }
        }
        said.sort_by_key(|(_, m)| m.timestamp);
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{channel::Quote, graph::Archive};

    fn line(ts: i64, speaker: &str, text: &str) -> Message {
        Message {
            timestamp: ts,
            sender: speaker.into(),
            group_id: Some("room".into()),
            text: text.into(),
            ..Default::default()
        }
        .authored()
    }

    #[test]
    fn writing_samples_exclude_unverified_words_and_ineligible_quote_bridges() {
        let mut a = Archive::default();
        a.insert("room", line(1, "writer", "dormant"));
        a.forget("room");
        let mut relay = line(2, "other", "private response");
        relay.voice_generation = Some(0);
        relay.quote = Some(Quote {
            id: 1,
            author: "writer".into(),
            text: String::new(),
        });
        a.insert("room", relay);
        let mut legacy = line(3, "writer", "unverified");
        legacy.original = None;
        a.insert("room", legacy);
        for (ts, text) in [(4, "yes"), (5, "yes"), (6, ""), (7, "\u{fffc}")] {
            let mut m = line(ts, "writer", text);
            m.text
                .push_str(&format!("\nprivate audio or sticker description {ts}"));
            a.insert("room", m);
        }
        let mut reply = line(8, "writer", "another");
        reply.quote = Some(Quote {
            id: 2,
            author: "other".into(),
            text: "embedded".into(),
        });
        a.insert("room", reply);
        let g = a.graph("room");
        assert!(g.visible(1));
        let said = g.spoken_by(&["writer"], 9, 15);
        assert_eq!(said.len(), 2);
        assert_eq!(said[0].1.text, "yes");
        assert_eq!(said[1].1.text, "another");
        assert!(said.iter().all(|(p, _)| p.is_none()));
    }

    #[test]
    fn a_mimic_sample_spans_older_topics_and_preserves_corrections_within_budget() {
        let mut a = Archive::default();
        let mut allowed = std::collections::BTreeSet::new();
        for i in 1..=320 {
            let text = if i == 119 {
                "Actually I stopped racing.".to_owned()
            } else {
                format!("topic {} line {i} {}", (i - 1) / 20, "Ž".repeat(240))
            };
            a.insert("room", line(i, "writer", &text));
            allowed.insert(i as usize);
        }
        let g = a.graph("room");
        let changed = g.observe(
            &serde_json::json!({"claims":[{
                "source":119,"kind":"view","about":"self","facet":"racing",
                "quote":"Actually I stopped racing.","change":"end"
            }]}),
            &allowed,
            false,
        );
        assert!(changed.contains(&119));
        let said = g.spoken_by(&["writer"], 321, mimic::MAX_MESSAGES);
        let cost: usize = said
            .iter()
            .map(|(p, m)| mimic::row(p.as_ref(), m).len())
            .sum();
        let windows = |ts: Vec<i64>| {
            ts.iter()
                .map(|t| (t - 1) / 20)
                .collect::<HashSet<_>>()
                .len()
        };
        let times: Vec<_> = said.iter().map(|(_, m)| m.timestamp).collect();
        assert!(cost <= mimic::MAX_SAMPLE_BYTES && said.len() >= mimic::MIN_MESSAGES);
        assert!(times.contains(&119) && times.last() == Some(&320));
        let recent = windows((1..=320).rev().take(times.len()).collect());
        let covered = windows(times);
        eprintln!("synthetic writing sample: {} rows, {cost} bytes, {recent} recent-only vs {covered} selected windows", said.len());
        assert_eq!(covered, 16);
        assert!(covered > recent);
    }
}
