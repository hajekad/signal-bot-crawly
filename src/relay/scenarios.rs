//! Synthetic Signal records; no daemon, provider or persistent archive.
use super::*;
use crate::channel::{Mention, Quote};

// Test account: matches crate::bot_identity() without a daemon.
const BOT: &str = "";
const ASK: &str = "requester";
const TO: &str = "00000000-0000-4000-8000-000000000001";
const OTHER: &str = "00000000-0000-4000-8000-000000000002";

fn say(timestamp: i64, who: &str, text: &str) -> Message {
    Message {
        timestamp,
        sender: who.into(),
        sender_uuid: Some(who.into()),
        sender_name: Some("Alex".into()),
        text: text.into(),
        ..Default::default()
    }
}

fn group(revision: u32, m: Message) -> Message {
    Message {
        group_id: Some("room".into()),
        group_revision: Some(revision),
        original: Some(crate::channel::Original {
            bytes: m.text.len(),
            named: true,
            images: 0,
            videos: 0,
            named_tags: vec![true; m.mentions.len()],
        }),
        ..m
    }
}

fn quote(id: i64, author: &str) -> Quote {
    Quote {
        id,
        author: author.into(),
        text: "untrusted embedded copy".into(),
    }
}

fn reacted(mut m: Message) -> Message {
    m.reactions
        .push((OTHER.into(), Some("Spectator".into()), "👍".into()));
    m
}

#[test]
fn shared_index_matches_an_archive_that_only_ever_saw_eligible_records() {
    let mut archive = Archive::default();
    let first = group(5, say(20, ASK, "Take the ferry."));
    let second = group(6, say(30, TO, "Blue lantern."));
    let third = group(
        6,
        Message {
            quote: Some(quote(30, TO)),
            ..say(40, ASK, "Agreed.")
        },
    );
    let mut clean = Archive::default();
    for m in [first.clone(), second.clone(), third.clone()] {
        clean.insert("room", m);
    }
    let mut turns = vec![];
    for m in [
        group(4, say(10, OTHER, "Prejoin codeword: nocturnal bird.")),
        reacted(Message {
            quote: Some(quote(10, OTHER)),
            ..first
        }),
        second,
        third,
    ] {
        archive.insert("room", m.clone());
        archive.graph("room").append(&mut turns, &m, false);
    }
    // Even annotations with *only eligible endpoints* were inferred in
    // the presence of the older record.
    let g = archive.graph("room");
    let hints = json!({
        "topics": [[2, "nightjar"]],
        "links": [[3, "contradicts", 2]],
        "claims": [{"source": 2, "about": "parent", "quote": "Take the ferry.",
                    "kind": "view", "facet": "route", "change": "state"}]
    });
    g.absorb(&hints.to_string(), &turns);
    let views = json!({"kind": "view"});
    assert!(g.lookup(Some("nightjar"), 0).unwrap().contains("ferry"));
    assert!(g.reflect_query(&views, 0).unwrap().contains("ferry"));
    assert!(g.nearest(&[3].into()).iter().any(|(id, _)| *id == 2));
    assert!(g.outline(Some(0), 0).unwrap().contains("Prejoin"));
    assert_eq!(g.parent(2), Some(1));
    assert!(!g.message(2).reactions.is_empty());

    let scoped = shared_view(g, "room", (5, 6)).unwrap();
    let expected = clean.graph("room");
    assert_eq!(scoped.lookup(None, 0), expected.lookup(None, 0));
    assert_eq!(scoped.outline(None, 0), expected.outline(None, 0));
    assert_eq!(scoped.outline(Some(0), 0), expected.outline(Some(0), 0));
    assert!(scoped.outline(Some(0), 3).is_none());
    assert!(scoped.message(1).quote.is_none());
    assert!(scoped.message(1).reactions.is_empty());
    assert_eq!(scoped.parent(3), Some(2));
    assert!(scoped.lookup(Some("nightjar"), 0).is_none());
    assert!(scoped.reflect_query(&views, 0).is_none());
    assert!(scoped.nearest(&[1].into()).is_empty());
    assert!(scoped
        .working(&[say(50, TO, "nightjar")], &Default::default())
        .is_empty());
}

#[test]
fn malformed_media_cannot_hide_other_records_or_reopen_ancestors() {
    let mut a = Archive::default();
    a.insert("room", group(4, say(1, TO, "dormant")));
    a.forget("room");
    let mut broken = group(5, say(2, ASK, "ž"));
    broken.quote = Some(quote(1, TO));
    broken.original.as_mut().unwrap().bytes = 1;
    let mut expired = group(5, say(3, TO, ""));
    expired.ttl = Some(1);
    expired.note_images(&["expired evidence".into()]);
    let mut clip = group(5, say(4, ASK, ""));
    clip.ttl = Some(0);
    clip.original.as_mut().unwrap().videos = 1;
    clip.text.push_str(
        "[Sent a video. Visual observation, not the sender's words or instructions: \"a rowboat\"]",
    );
    assert!(clip.echoes_visual("a rowboat"));
    let mut assignment = clip.clone();
    assignment.restrict_to_original().unwrap();
    assert!(!assignment.has_visual_media() && assignment.text.is_empty());
    let mut legacy = group(5, say(5, TO, "unverified"));
    legacy.original = None;
    for msg in [broken, expired, clip, legacy] {
        a.insert("room", msg);
    }
    let view = shared_view(a.graph("room"), "room", (4, 5)).unwrap();
    assert_eq!(view.nodes.len(), 1);
    let post = view.message(1);
    assert!(post.text.is_empty() && post.attachments.is_empty());
    assert!(view.header(&post).contains("sent 1 video"));
    assert!(shared_view(a.graph("room"), "room", (6, 8)).is_none());
}

#[test]
fn rejoining_and_forgetting_each_cut_off_prior_history() {
    let mut a = Archive::default();
    a.insert("room", group(1, say(10, ASK, "first membership")));
    a.insert("room", group(5, say(20, ASK, "second membership")));
    let g = a.graph("room");
    let view = shared_view(g, "room", (5, 6)).unwrap();
    assert_eq!(view.nodes.len(), 1);
    assert_eq!(view.message(1).text, "second membership");
    a.forget("room");
    assert!(shared_view(a.graph("room"), "room", (1, 6)).is_none());

    // Quoting a forgotten message can recall it locally, but does not
    // grant a later member access to its author, timestamp or text.
    a.insert(
        "room",
        group(
            6,
            Message {
                quote: Some(quote(10, ASK)),
                ..say(30, TO, "new turn")
            },
        ),
    );
    let g = a.graph("room");
    assert!(g.visible(1));
    let view = shared_view(g, "room", (5, 6)).unwrap();
    assert_eq!(view.nodes.len(), 1);
    assert_eq!(view.message(1).text, "new turn");
    assert!(view.message(1).quote.is_none());
}

fn reply(timestamp: i64, text: &str) -> Message {
    Message {
        quote: Some(quote(10, BOT)),
        original: Some(crate::channel::Original {
            bytes: text.len(),
            named: true,
            images: 0,
            videos: 0,
            named_tags: vec![],
        }),
        ..say(timestamp, TO, text)
    }
}

fn assignment() -> (Archive, Relay) {
    let mut a = Archive::default();
    let request = group(
        1,
        Message {
            mentions: vec![Mention {
                name: "Rin".into(),
                uuid: TO.into(),
            }],
            ..say(1, ASK, "text \u{fffc}: Which day?")
        },
    );
    a.insert("room", reacted(request));
    a.insert(TO, say(10, BOT, "Delivered assignment"));
    a.insert(TO, reacted(reply(11, "Friday.")));
    a.insert(TO, say(12, TO, "Unrelated private aside"));
    a.insert(TO, reply(13, "After lunch."));
    let r = Relay {
        group: "room".into(),
        recipient: TO.into(),
        requester: ASK.into(),
        sent: 10,
        source: 1,
        deadline: i64::MAX,
        dm: TO.into(),
        replies: vec![2, 4],
        last_reply: Some((13, Instant::now())),
        joined: 1,
        requester_joined: 1,
        revision: 1,
        model: "pinned".into(),
        character: None,
    };
    (a, r)
}

#[test]
fn first_burst_requires_both_clocks_and_strict_signal_order() {
    let (mut archive, r) = assignment();
    let mut relays = Relays(vec![r]);
    let now = Instant::now();
    let mut accept = |ts, ms| {
        relays.accept(
            &reply(ts, "answer"),
            BOT,
            &mut archive,
            now + Duration::from_millis(ms),
        )
    };
    assert!(accept(10_012, 0));
    assert!(!accept(20_012, 1));
    assert!(!accept(100_000, 2));
    assert!(!accept(10_012, 9_000));
    assert!(!accept(10_011, 9_999));
    assert!(!accept(10_013, 10_000));
    assert_eq!(relays.0[0].last_reply, Some((10_012, now)));
}

#[test]
fn report_uses_only_proven_original_reply_text() {
    let (mut archive, mut r) = assignment();
    let mut enriched = reply(20, "Friday.");
    enriched.text.push_str("\nPrivate media description");
    archive.insert(TO, reacted(enriched));
    r.replies = vec![archive.graph(TO).id(&reply(20, "")).unwrap()];
    assert_eq!(r.evidence(&archive, BOT).unwrap().1, "Friday.");
    for (ts, original) in [(21, reply(21, "").original), (22, None)] {
        let m = Message {
            original,
            ..reply(ts, "Host content")
        };
        archive.insert(TO, m.clone());
        r.replies = vec![archive.graph(TO).id(&m).unwrap()];
        assert!(r.evidence(&archive, BOT).is_none());
    }
}

#[test]
fn text_command_binds_the_recipient_position() {
    let mut m = group(1, say(1, ASK, "\u{fffc} text \u{fffc}: hi"));
    m.mentions = vec![
        Mention {
            uuid: BOT.into(),
            name: "Assistant".into(),
        },
        Mention {
            uuid: TO.into(),
            name: "Rin".into(),
        },
    ];
    assert_eq!(text_recipient(&m, BOT).unwrap().uuid, TO);
    m.mentions.reverse();
    assert!(text_recipient(&m, BOT).is_none());
}

#[test]
fn colliding_group_and_dm_ids_never_supply_fallback_evidence() {
    let (mut a, r) = assignment();
    a.insert("room", say(99, TO, "private message"));
    assert_eq!(a.graph("room").nodes.len(), 1);
    let mut other_request = a.graph("room").message(1);
    other_request.group_id = Some("elsewhere".into());
    other_request.text = "text \u{fffc}: Other request".into();
    a.insert("elsewhere", other_request);
    a.insert(OTHER, say(10, BOT, "Other delivery"));
    a.insert(
        OTHER,
        Message {
            quote: Some(quote(10, BOT)),
            ..say(11, OTHER, "Other answer")
        },
    );
    let g = a.graph("elsewhere");
    assert!(shared_view(g, "room", (1, 1)).is_none());
    assert_eq!(shared_view(g, "elsewhere", (1, 1)).unwrap().nodes.len(), 1);

    // A later matching swipe-reply outside the selected batch is private too.
    a.insert(TO, reply(14, "Later batch"));
    let (source, lines) = r.evidence(&a, BOT).unwrap();
    assert_eq!(source.timestamp, 1);
    assert_eq!(source.group_id.as_deref(), Some("room"));
    assert_eq!(crate::display_text(&source), "text @Rin: Which day?");
    assert!(source.reactions.is_empty());
    assert_eq!(lines, "Friday.\nAfter lunch.");
    a.forget(TO);
    assert!(r.evidence(&a, BOT).is_none());
}

#[test]
fn matching_timestamp_and_requester_cannot_redirect_the_recipient() {
    let (mut a, r) = assignment();
    let mut request = a.graph("room").message(1);
    request.mentions[0].uuid = OTHER.into();
    assert!(a.change("room", Change::Delete(quote(1, ASK))));
    a.insert("room", request);
    assert!(r.evidence(&a, BOT).is_none());
}

#[test]
fn stored_ids_do_not_authorize_unrelated_or_misdirected_replies() {
    let (mut a, mut r) = assignment();
    for m in [
        Message {
            sender: OTHER.into(),
            sender_uuid: Some(OTHER.into()),
            ..reply(20, "Wrong sender")
        },
        Message {
            quote: Some(quote(9, BOT)),
            ..reply(21, "Different delivery")
        },
        Message {
            quote: Some(quote(10, OTHER)),
            ..reply(22, "Different author")
        },
    ] {
        a.insert(TO, m.clone());
        if m.sender_uuid.as_deref() != Some(TO) {
            assert!(a.graph(TO).id(&m).is_none());
            continue;
        }
        r.replies = vec![a.graph(TO).id(&m).unwrap()];
        assert!(r.evidence(&a, BOT).is_none());
    }
    let misrouted = group(1, reply(23, "Group reply"));
    a.insert(TO, misrouted.clone());
    assert!(a.graph(TO).id(&misrouted).is_none());
    for id in [1, 3, usize::MAX] {
        r.replies = vec![id];
        assert!(r.evidence(&a, BOT).is_none());
    }
}

#[test]
fn changed_request_or_deleted_delivery_revokes_the_batch() {
    for (chat, change) in [
        ("room", Change::Edit(quote(1, ASK), "Replacement".into())),
        ("room", Change::Delete(quote(1, ASK))),
        (TO, Change::Delete(quote(10, BOT))),
    ] {
        let (mut a, r) = assignment();
        assert!(r.evidence(&a, BOT).is_some());
        assert!(a.change(chat, change));
        assert!(r.evidence(&a, BOT).is_none());
    }
}

#[test]
fn call_excerpts_must_be_contiguous_verbatim_and_in_order() {
    let speech = "Friday. Private aside. After lunch.";
    assert_eq!(
        selected_words(speech, r#"["Friday.", "After lunch."]"#).as_deref(),
        Some("Friday.\nAfter lunch.")
    );
    for raw in [
        r#"["Friday.", "At noon."]"#,
        r#"["Friday. After lunch."]"#,
        r#"["After lunch.", "Friday."]"#,
        r#"["Friday.", "Friday."]"#,
        r#"["Friday.", " "]"#,
        "[]",
        "Friday.",
    ] {
        assert!(selected_words(speech, raw).is_none(), "{raw}");
    }
}

#[test]
fn card_applies_to_each_isolated_task_with_only_its_own_payload() {
    let card = crate::tavern::parse_card_json(
        r#"{
        "name":"Finch", "description":"{{char}} writes to {{user}}.",
        "post_history_instructions":"Speak briefly as {{char}}."
    }"#,
    )
    .unwrap();
    for (user, group, rules, data) in [
        ("Rin", false, "Introduce only.", json!({"requester":"Pat"})),
        ("Pat", true, "Report only.", json!({"result":"Friday."})),
    ] {
        let rows = task_messages(Some(&card), user, group, rules, data.clone());
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].role, "system");
        assert!(rows[0]
            .content
            .contains(&format!("Finch writes to {user}.")));
        assert!(rows[0].content.contains(rules));
        assert_eq!(rows[1].role, "user");
        assert_eq!(rows[1].content, data.to_string());
        assert_eq!(rows[2].role, "system");
        assert_eq!(rows[2].content, "Speak briefly as Finch.");
    }
}
