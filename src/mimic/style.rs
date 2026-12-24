//! Aggregate writing habits from the same authored turns as the card excerpt.

use crate::channel::Message;

#[derive(Default)]
struct Sample {
    lengths: Vec<usize>,
    questions: usize,
    emoji: usize,
}

impl Sample {
    fn add(&mut self, length: usize, question: bool, emoji: bool) {
        self.lengths.push(length);
        self.questions += usize::from(question);
        self.emoji += usize::from(emoji);
    }

    fn median(&mut self) -> usize {
        self.lengths.sort_unstable();
        let mid = self.lengths.len() / 2;
        (self.lengths[mid] + self.lengths[(self.lengths.len() - 1) / 2]).div_ceil(2)
    }

    fn pct(&self, count: usize) -> usize {
        percent(count, self.lengths.len())
    }
}

fn percent(count: usize, total: usize) -> usize {
    (100 * count + total / 2) / total
}

// Count messages, not glyphs: a joined family or a modified hand counts once.
fn likely_emoji(c: char) -> bool {
    matches!(c, '\u{1f1e6}'..='\u{1f1ff}' | '\u{1f300}'..='\u{1f6ff}'
        | '\u{1f900}'..='\u{1faff}' | '\u{fe0f}' | '❤' | '♥' | '☺' | '✨' | '✅')
}

/// Numeric evidence is for the builder. Keep only the strong, qualitative
/// signals in the character's own instructions, even with a weak writer.
#[derive(Default)]
pub(super) struct Profile {
    pub measures: String,
    pub cues: String,
}

pub(super) fn profile(said: &[(Option<Message>, Message)]) -> Profile {
    let mut all = Sample::default();
    let mut replies = Sample::default();
    let mut plain = Sample::default();
    let (mut cased, mut lower, mut multiline) = (0, 0, 0);
    let (mut periods, mut exclamations, mut ellipses) = (0, 0, 0);
    for (parent, message) in said {
        let text = message.text.trim();
        if text.is_empty() {
            continue;
        }
        let length = text.chars().count();
        let emoji = text.chars().any(likely_emoji);
        let question = text.ends_with(['?', '？', '؟']);
        all.add(length, question, emoji);
        // A missing graph parent needn't mean an unquoted turn.
        if parent.is_some() || message.quote.is_some() {
            replies.add(length, question, emoji);
        } else {
            plain.add(length, question, emoji);
        }
        if let Some(first) = text.chars().find(|c| c.is_lowercase() || c.is_uppercase()) {
            cased += 1;
            lower += usize::from(first.is_lowercase());
        }
        multiline += usize::from(text.contains(['\n', '\r', '\u{2028}', '\u{2029}']));
        if text.ends_with("...") || text.ends_with('…') {
            ellipses += 1;
        } else if text.ends_with(['.', '。', '．']) {
            periods += 1;
        } else if text.ends_with(['!', '！']) {
            exclamations += 1;
        }
    }
    let n = all.lengths.len();
    if n == 0 {
        return Profile::default();
    }
    let median = all.median();
    let short = all.pct(all.lengths.partition_point(|&len| len <= 10));
    let long = all.pct(n - all.lengths.partition_point(|&len| len < 100));
    let mut result = format!(
        "{n} messages: median {median} chars; ≤10 chars {short}%, ≥100 chars {long}%. \
         Ends with period {}%, ? {}%, ! {}%, ellipsis {}%. Multiline {}%, likely emoji {}%.",
        all.pct(periods),
        all.pct(all.questions),
        all.pct(exclamations),
        all.pct(ellipses),
        all.pct(multiline),
        all.pct(all.emoji),
    );
    if cased > 0 {
        result.push_str(&format!(
            " First cased letter lowercase {}% (n={cased}).",
            percent(lower, cased)
        ));
    }

    // Keep only sizable observed contrasts, with enough turns on both sides.
    let (r, p) = (replies.lengths.len(), plain.lengths.len());
    if r >= 10 && p >= 10 {
        let mut differences = Vec::new();
        let (a, b) = (replies.median(), plain.median());
        if a.abs_diff(b) >= 5 && a.max(b) * 2 >= a.min(b) * 3 {
            differences.push(format!("median chars {a} vs {b}"));
        }
        for (label, a, b) in [
            ("ends in ?", replies.questions, plain.questions),
            ("likely emoji", replies.emoji, plain.emoji),
        ] {
            let (a, b) = (replies.pct(a), plain.pct(b));
            if a.abs_diff(b) >= 25 {
                differences.push(format!("{label} {a}% vs {b}%"));
            }
        }
        if !differences.is_empty() {
            result.push_str(&format!(
                " Explicit replies ({r}) vs unquoted ({p}): {}.",
                differences.join(", ")
            ));
        }
    }
    let mut cues = Vec::new();
    if n >= super::MIN_MESSAGES {
        if cased >= 10 && percent(lower, cased) >= 85 {
            cues.push("usually start lowercase");
        } else if cased >= 10 && percent(lower, cased) <= 10 {
            cues.push("usually capitalize the first word");
        }
        if median <= 35 && long < 15 {
            cues.push("favor brief messages");
        } else if long >= 60 {
            cues.push("often develop a thought over several sentences");
        }
        if all.pct(periods) <= 5 && all.pct(all.questions + exclamations + ellipses) < 50 {
            cues.push("usually omit the final period");
        } else if all.pct(periods) >= 60 {
            cues.push("usually end statements with a period");
        }
        if all.pct(multiline) >= 40 {
            cues.push("often break thoughts across lines");
        }
        if all.pct(all.emoji) <= 5 {
            cues.push("rarely use emoji");
        } else if all.pct(all.emoji) >= 40 {
            cues.push("often include emoji");
        }
    }
    let cues = if cues.is_empty() {
        String::new()
    } else {
        format!(" Writing tendencies: {}.", cues.join("; "))
    };
    Profile {
        measures: result,
        cues,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text: &str) -> Message {
        Message {
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn only_authored_nonblank_text_contributes() {
        let parent = msg("PRIVATE\nSECRET 😄?");
        assert!(profile(&[(Some(parent.clone()), msg(" \n"))])
            .measures
            .is_empty());
        let result = profile(&[(Some(parent), msg("  řeka… ")), (None, msg("Žluť."))]);
        assert_eq!(
            result.measures,
            "2 messages: median 5 chars; ≤10 chars 100%, ≥100 chars 0%. \
            Ends with period 50%, ? 0%, ! 0%, ellipsis 50%. Multiline 0%, likely emoji 0%. \
            First cased letter lowercase 50% (n=2)."
        );
    }

    #[test]
    fn unicode_boundaries_and_uncased_turns() {
        let result = profile(&[
            (None, msg(&"猫".repeat(10))),
            (None, msg(&"猫".repeat(100))),
            (None, msg("👩‍💻\n👍🏽！")),
            (None, msg("何？")),
        ])
        .measures;
        assert!(result.contains("≤10 chars 75%, ≥100 chars 25%"));
        assert!(result.contains("? 25%, ! 25%"));
        assert!(result.contains("Multiline 25%, likely emoji 25%"));
        assert!(!result.contains("lowercase"));
    }

    #[test]
    fn only_report_supported_contrasts_even_when_a_quote_is_unresolved() {
        let mut said = vec![(None, msg("delší zpráva.")); 10];
        said.extend(vec![(Some(msg("parent")), msg("👍?")); 9]);
        assert!(!profile(&said).measures.contains(" vs "));
        let mut reply = msg("🙂?");
        reply.quote = Some(crate::channel::Quote {
            id: 1,
            author: "peer".into(),
            text: String::new(),
        });
        said.push((None, reply));
        let result = profile(&said);
        assert!(result.cues.contains("start lowercase"));
        let result = result.measures;
        assert!(result.ends_with(
            "Explicit replies (10) vs unquoted (10): median chars 2 vs 13, \
            ends in ? 100% vs 0%, likely emoji 100% vs 0%."
        ));
        assert!(result.len() <= 500);
        for (_, message) in &mut said[..10] {
            message.text = "😄?".into();
        }
        assert!(!profile(&said).measures.contains(" vs "));
    }
}
