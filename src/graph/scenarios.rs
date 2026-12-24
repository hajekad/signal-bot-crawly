//! Synthetic Signal sources only. Exercise the same archive, selectors,
//! compaction and provider serialization used by the event loop.
use super::*;
use crate::{channel::Mention, scheduler::iso_day_ms};
use serde_json::{json, Value};

fn say(t: i64, author: &str, text: &str) -> Message {
    Message {
        group_id: Some("a".into()),
        timestamp: t,
        sender: author.into(),
        sender_uuid: Some(author.into()),
        sender_name: Some("Alex".into()),
        text: text.into(),
        ttl: Some(0),
        ..Default::default()
    }
}
fn quote(t: i64, author: &str) -> Quote {
    Quote {
        id: t,
        author: author.into(),
        text: "stale embedded copy".into(),
    }
}
fn add(a: &mut Archive, chat: &str, rows: &mut Vec<ChatMessage>, m: Message) {
    a.insert(chat, m.clone());
    a.graph(chat)
        .append(rows, &m, identity(&m) == crate::bot_identity().0);
}
fn claim(source: usize, about: &str, quote: &str) -> Value {
    json!({"source":source,"about":about,"quote":quote,"kind":"view","facet":"route","change":"state"})
}
fn day(s: &str) -> i64 {
    iso_day_ms(s).unwrap()
}

#[test]
fn private_review_sees_the_quoted_caption_without_the_vision_note() {
    let mut a = Archive::default();
    let mut photo = say(1, "x", "Our crossing");
    photo.profile_labels(&Default::default());
    photo.note_images(&["private observation of a lighthouse".into()]);
    a.insert("a", photo);
    let reply = Message {
        quote: Some(quote(1, "x")),
        ..say(2, "y", "When?")
    };
    a.insert("a", reply.clone());
    let g = a.graph("a");
    let editor = g.continuity(&reply, None);
    assert!(editor.contains("Our crossing") && editor.contains("sent 1 image"));
    assert!(!editor.contains("lighthouse"));
    let chat = g.continuity(&reply, Some(&HashSet::from([1])));
    assert!(chat.contains("lighthouse"));
}

#[test]
fn branch_keeps_a_change_of_frame_and_does_not_count_an_echo_as_confirmation() {
    let mut a = Archive::default();
    let bot = &crate::bot_identity().0;
    let mut parent = None;
    let mut rows = vec![];
    for (i, (author, text)) in [
        ("x", "What is actually in the shipping log?"),
        (bot.as_str(), "Imagine a silver compass below the deck."),
        ("x", "Back to the actual shipping log, please."),
        (bot, "Which page are you looking at?"),
        ("y", "I remember the sea."),
        (bot, "Does the log say when the ship sailed?"),
        ("y", "A silver compass below the deck."),
    ]
    .into_iter()
    .enumerate()
    {
        let t = i as i64 + 1;
        add(
            &mut a,
            "a",
            &mut rows,
            Message {
                quote: parent,
                ..say(t, author, text)
            },
        );
        parent = Some(quote(t, author));
    }
    let g = a.graph("a");
    let first = g.continuity(&g.message(2), None);
    assert!(first.contains("Quoted now") && first.contains("actually in the shipping log"));
    let tip = g.message(7);
    let notes = g.continuity(&tip, None);
    assert!(
        notes.contains("Earliest visible turn") && notes.contains("actually in the shipping log")
    );
    assert!(notes.contains("Your first reply") && notes.contains("Imagine a silver compass"));
    assert!(notes.contains("Quoted now") && notes.contains("when the ship sailed"));
    assert!(
        notes.contains("Back to the actual shipping log") && notes.contains("appears in MsgRef2")
    );
    assert!(notes.contains("came from you"));
    assert!(crate::conversation::outgoing(&notes).is_none());
    a.change("a", Change::Delete(quote(2, bot)));
    let surviving = a.graph("a").continuity(&tip, None);
    assert!(!surviving.contains("appears in MsgRef2"));
    assert!(!surviving.contains("came from you"));
    assert!(!surviving.contains("Imagine a silver compass"));
    assert!(!surviving.contains("actually in the shipping log"));
}

#[test]
fn revoking_the_last_quote_bridge_hides_all_its_projections_before_and_after_restart() {
    let root = std::env::temp_dir().join(format!(
        "crawly-bridge-{}-{}",
        std::process::id(),
        retention::now()
    ));
    let open = || Archive::open(Vault::new(&root.join("state"), "test-only", "account"));
    let mut a = open();
    a.insert("a", say(1, "x", "Sapphire ledger"));
    a.insert(
        "a",
        Message {
            quote: Some(quote(1, "x")),
            ..say(2, "y", "second page")
        },
    );
    a.forget("a");
    let now = retention::now();
    a.insert(
        "a",
        Message {
            quote: Some(quote(2, "y")),
            ..say(3, "z", "Which page?")
        },
    );
    a.insert(
        "a",
        Message {
            quote: Some(quote(1, "x")),
            ttl: Some(30),
            ..say(now, "z", "Another path")
        },
    );
    a.insert("a", say(now + 1, "z", "independent note"));
    a.reflect();
    assert!(a.graph("a").lookup(Some("sapphire"), 0).is_some());
    assert!(a.change("a", Change::Delete(quote(3, "z"))));
    assert_eq!(a.graph("a").shape(now), (3, 1));
    assert!(a.graph("a").visible(1) && !a.graph("a").visible(2));
    assert_eq!(a.expire(now + 30_000), ["a"]);
    for mut archive in [a, open()] {
        archive.reflect();
        let g = archive.graph("a");
        assert_eq!(g.shape(now + 30_000), (1, 2));
        assert_eq!(g.topology(now + 30_000).seeds.len(), 1);
        assert!(g.lookup(Some("sapphire"), 0).is_none());
        assert!(g.nearest(&[1].into()).is_empty());
        assert!(!g.outline(None, 0).unwrap().contains("Sapphire"));
        assert!(!g.phrases.contains_key(&1) && !g.knowledge.docs.contains_key(&1));
        let mut history = vec![];
        g.restore_recent(&mut history, &[]);
        assert_eq!(history.len(), 1);
        assert!(history[0].content.contains("independent note"));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn typed_version_weights_reach_the_portrait_once_and_follow_source_lifetime() {
    let mut a = Archive::default();
    let mut rows = vec![];
    add(&mut a, "a", &mut rows, say(1, "x", "North."));
    add(
        &mut a,
        "a",
        &mut rows,
        Message {
            quote: Some(quote(1, "x")),
            ..say(2, "x", "South instead.")
        },
    );
    let before = a.revision();
    let mut replace = claim(2, "self", "South instead.");
    replace["change"] = json!("replace");
    a.graph("a").absorb(
        &json!({"claims":[claim(1,"self","North."),replace],
        "links":[[2,"related_to",1]]})
        .to_string(),
        &rows,
    );
    assert!(a.revision() > before);
    let g = a.graph("a");
    let map = g.topology(3);
    assert_eq!(map.seeds.len(), 2);
    assert_eq!(map.edges.len(), 1);
    assert_eq!(map.edges[0].weight, 5.);
    assert_eq!(map.edges[0].semantic, 0.);
    assert!(g.nearest(&[1].into())[0]
        .1
        .contains("revises MsgRef1 w=5.00"));
    a.change("a", Change::Edit(quote(2, "x"), "Unknown.".into()));
    assert_eq!(a.graph("a").topology(3).edges[0].weight, 3.);
    a.forget("a");
    assert_eq!(a.graph("a").shape(3), (0, 2));
    assert!(a.graph("a").topology(3).edges.is_empty());
}

#[test]
fn claim_tags_require_the_exact_signal_span_not_a_name_prefix_or_typed_copy() {
    let mut a = Archive::default();
    let mut rows = vec![];
    let mut m = say(1, "x", "😀 \u{fffc} spoke. \u{fffc} left. @Ann returned.");
    for (name, id) in [("Ann", "y"), ("Anna", "z")] {
        m.mentions.push(Mention {
            name: name.into(),
            uuid: id.into(),
        });
    }
    add(&mut a, "a", &mut rows, m);
    let g = a.graph("a");
    g.absorb(
        &json!({"claims":[claim(1,"tag1","@Anna left"),claim(1,"tag2","@Ann"),
        claim(1,"tag1","@Ann returned."),claim(1,"tag2","@Anna left")]})
        .to_string(),
        &rows,
    );
    assert_eq!(g.knowledge.claims[&1].len(), 1);
    assert_eq!(g.knowledge.claims[&1][0].subject, g.peer("z"));
}

#[test]
fn same_named_voices_and_isolated_deliveries_never_revise_one_another() {
    let mut a = Archive::default();
    let bot = &crate::bot_identity().0;
    let mut rows = vec![];
    for n in 1..=3 {
        add(
            &mut a,
            "a",
            &mut rows,
            Message {
                character: Some("Pilot".into()),
                voice_generation: (n == 3).then_some(0),
                ..say(n, bot, "I prefer this route.")
            },
        );
        a.switch_voice("a");
    }
    let g = a.graph("a");
    let mut claims: Vec<_> = (1..=3)
        .map(|id| claim(id, "self", "I prefer this route."))
        .collect();
    claims[1]["change"] = json!("replace");
    g.absorb(&json!({"claims":claims}).to_string(), &rows);
    assert!(g.knowledge.relations.is_empty());
    assert!(!g.knowledge.claims.contains_key(&3));
    assert_eq!(
        g.reflect_query(&json!({"kind":"view"}), 0)
            .unwrap()
            .lines()
            .count(),
        2
    );
    let mut restored = vec![];
    g.restore_recent(&mut restored, &[]);
    assert!(restored
        .iter()
        .all(|m| m.role == "user" && m.content.contains("previous voice")));
}

#[test]
fn direction_is_not_profile_name_addressee_or_consensus() {
    let mut a = Archive::default();
    let mut rows = vec![];
    let mut m = say(10, "x", "I think \u{fffc} prefers the train.");
    m.mentions.push(Mention {
        name: "Alex".into(),
        uuid: "y".into(),
    });
    add(&mut a, "a", &mut rows, m);
    add(
        &mut a,
        "a",
        &mut rows,
        Message {
            quote: Some(quote(10, "x")),
            ..say(20, "y", "I do not prefer the train.")
        },
    );
    add(
        &mut a,
        "a",
        &mut rows,
        Message {
            sender_name: Some("Renamed".into()),
            ..say(30, "x", "I prefer to walk.")
        },
    );
    add(
        &mut a,
        "a",
        &mut rows,
        Message {
            quote: Some(quote(20, "y")),
            ..say(40, "x", "You prefer to cycle.")
        },
    );
    let g = a.graph("a");
    let input: Value = serde_json::from_str(&g.compaction_input(&rows)).unwrap();
    assert_eq!(input[0]["speaker"], input[2]["speaker"]);
    assert_eq!(input[0]["tags"], json!([2]));
    assert_eq!(input[1]["parent"], 1);
    assert_eq!(input[1]["speaker"], 2);
    assert!(!input.to_string().contains("stale embedded copy"));
    let proposed = json!({"keep":[3,99],"summary":"Invented agreement","links":[[2,"supersedes",1]],"claims":[
        claim(1,"tag1","@Alex prefers the train"),claim(2,"self","prefer the train"),
        claim(3,"self","I prefer to walk."),claim(4,"parent","You prefer to cycle."),
        claim(1,"tag2","I think"),claim(1,"Alex","I think"),claim(2,"self","I prefer to walk."),
        claim(3,"parent","I prefer to walk."),claim(50,"world","no source")
    ]});
    let notes = g.absorb(&proposed.to_string(), &rows);
    assert_eq!(g.knowledge.claims.values().map(Vec::len).sum::<usize>(), 4);
    assert_eq!(g.links[&(2, 1)].0, "contradicts");
    let xy = g
        .reflect_query(&json!({"observer":1,"subject":2,"kind":"view"}), 0)
        .unwrap();
    assert!(xy.contains("I think @Alex") && xy.contains("You prefer to cycle."));
    assert!(!xy.contains("walk") && !xy.contains("do not"));
    let yy = g
        .reflect_query(&json!({"observer":2,"subject":2,"kind":"view"}), 0)
        .unwrap();
    assert!(yy.contains("I do not prefer the train.") && !yy.contains("cycle"));
    assert!(g
        .reflect_query(&json!({"observer":2,"subject":1,"kind":"view"}), 0)
        .is_none());
    assert!(g.reflect_query(&json!({"chat":"b"}), 0).is_none());
    assert!(g
        .reflect_query(&json!({"observer":1,"subject":1,"kind":"view"}), 0)
        .unwrap()
        .contains("walk"));
    let notes = g.absorb("malformed extraction", &notes);
    assert!(notes[0].content.contains("Renamed (p1)"));
    assert!(!notes[0].content.contains("Invented agreement"));
    assert!(notes[0].pins.contains(&3) && !notes[0].pins.contains(&99));
}

#[test]
fn valid_time_report_time_retractions_and_competing_accounts() {
    let mut a = Archive::default();
    let mut rows = vec![];
    let mut claims = vec![];
    for (i, (who, date, report, text, change)) in [
        ("x", "2024-01-01", "2024-01-02", "north", "state"),
        ("x", "2024-03-01", "2024-04-04", "west", "replace"),
        ("y", "2024-01-01", "2024-01-03", "south", "state"),
        ("x", "2024-02-29", "2024-04-05", "east", "replace"),
        ("x", "2024-05-01", "2024-05-02", "withdrawn", "end"),
    ]
    .into_iter()
    .enumerate()
    {
        let text = format!("{text} effective {date}");
        add(&mut a, "a", &mut rows, say(day(report), who, &text));
        let mut c = claim(i + 1, "world", &text);
        c["from"] = json!(date);
        c["change"] = json!(change);
        claims.push(c);
    }
    let mut invented = claim(1, "world", "north");
    invented["from"] = json!("2024-02-02");
    invented["facet"] = json!("made up");
    claims.push(invented);
    let mut plan = claim(1, "world", "north effective 2024-01-01");
    plan["kind"] = json!("plan");
    plan["from"] = json!("2024-01-01");
    claims.push(plan);
    let g = a.graph("a");
    g.absorb(&json!({"claims":claims}).to_string(), &rows);
    assert_eq!(g.knowledge.claims[&1].len(), 1);
    assert_eq!(iso_day_ms("2023-02-29"), None);
    let as_of = |t: &str| g.reflect_query(&json!({"as_of_ms":day(t)}), 0).unwrap();
    assert!(as_of("2024-02-28").contains("north"));
    assert!(as_of("2024-02-29").contains("east"));
    let march = as_of("2024-03-10");
    assert!(march.contains("west") && march.contains("south"));
    assert!(!march.contains("north") && !march.contains("east"));
    let known = g
        .reflect_query(
            &json!({"as_of_ms":day("2024-03-10"),"reported_by_ms":day("2024-03-10")}),
            0,
        )
        .unwrap();
    assert!(known.contains("north") && !known.contains("west"));
    let may = as_of("2024-05-10");
    assert!(may.contains("withdrawal") && may.contains("south") && !may.contains("west"));
}

#[test]
fn sealed_hints_survive_restart_but_never_outlive_support_or_cross_rooms() {
    let root = std::env::temp_dir().join(format!(
        "crawly-hints-{}-{}",
        std::process::id(),
        retention::now()
    ));
    let open = || Archive::open(Vault::new(&root.join("state"), "test-only", "account"));
    let mut a = open();
    let mut rows = vec![];
    add(&mut a, "a", &mut rows, say(1, "x", "My route is west."));
    add(&mut a, "a", &mut rows, say(2, "y", "crossing"));
    a.insert(
        "b",
        Message {
            group_id: Some("b".into()),
            ..say(1, "x", "Another room")
        },
    );
    let hints = json!({"claims":[claim(1,"self","My route is west.")],"topics":[[1,"astronaut"]]})
        .to_string();
    let query = json!({"kind":"view","observer":1,"subject":1});
    a.graph("a").absorb(&hints, &rows);
    assert!(a.graph("a").lookup(Some("astronaut"), 0).is_some());
    assert!(a.graph("b").reflect_query(&query, 0).is_none());
    drop(a);
    let mut a = open();
    assert!(a
        .graph("a")
        .reflect_query(&query, 0)
        .unwrap()
        .contains("west"));
    assert!(a.change("a", Change::Edit(quote(2, "y"), "changed".into())));
    assert!(a.graph("a").reflect_query(&query, 0).is_none());
    drop(a);
    let mut a = open();
    assert!(a.graph("a").reflect_query(&query, 0).is_none());
    assert!(a.graph("a").lookup(Some("astronaut"), 0).is_none());
    a.graph("a").absorb(&hints, &rows[..1]);
    a.forget("a");
    a.insert(
        "a",
        Message {
            quote: Some(quote(1, "x")),
            ..say(3, "y", "why?")
        },
    );
    drop(a);
    let mut a = open();
    let g = a.graph("a");
    assert!(g.outline(Some(0), 0).unwrap().contains("west"));
    assert!(g.reflect_query(&query, 0).is_none());
    assert!(g.outline(Some(0), 1).is_none());
    assert!(a.change("a", Change::Delete(quote(1, "x"))));
    drop(a);
    let mut a = open();
    let g = a.graph("a");
    assert!(g.reflect_query(&query, 0).is_none());
    assert!(!g.outline(None, 0).unwrap().contains("west"));
    assert!(a
        .graph("b")
        .outline(None, 0)
        .unwrap()
        .contains("Another room"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn restored_claim_binds_to_the_late_parent_after_all_sources_are_visible() {
    let root = std::env::temp_dir().join(format!(
        "crawly-parent-hints-{}-{}",
        std::process::id(),
        retention::now()
    ));
    let open = || Archive::open(Vault::new(&root.join("state"), "test-only", "account"));
    let mut a = open();
    let mut rows = vec![];
    add(
        &mut a,
        "a",
        &mut rows,
        Message {
            quote: Some(quote(1, "y")),
            ..say(2, "x", "You prefer west.")
        },
    );
    a.insert("a", say(1, "y", "Which way?"));
    a.graph("a").absorb(
        &json!({"claims":[claim(1,"parent","You prefer west.")]}).to_string(),
        &rows,
    );
    drop(a);
    let mut a = open();
    let g = a.graph("a");
    let q = json!({"observer":g.author(1),"subject":g.author(2),"kind":"view"});
    assert!(g.reflect_query(&q, 0).unwrap().contains("You prefer west."));
    assert!(a.change("a", Change::Delete(quote(1, "y"))));
    assert!(open().graph("a").reflect_query(&q, 0).is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn withdrawing_a_candidate_rebuilds_the_same_weighted_links_as_clean_history() {
    let mut a = Archive::default();
    let mut timed = Archive::default();
    let t = retention::now();
    let mut clean = Archive::default();
    let messages = [
        "station spare",
        "station apple",
        "station cherry",
        "station blueberry",
        "station lights",
        "station departure",
    ];
    for (i, text) in messages.iter().enumerate() {
        let mut m = say(t + i as i64 + 1, "x", text);
        a.insert("a", m.clone());
        if i != 4 {
            clean.insert("a", m.clone());
        } else {
            m.ttl = Some(60);
        }
        timed.insert("a", m);
    }
    assert!(a.graph("a").links.contains_key(&(6, 5)));
    assert!(a.change("a", Change::Delete(quote(t + 5, "x"))));
    assert_eq!(timed.expire(t + 60_005), ["a"]);
    let edges = |g: &Graph| {
        g.links
            .iter()
            .map(|(&(a, b), &(_, w))| ((g.nodes[&a].timestamp, g.nodes[&b].timestamp), w))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(edges(a.graph("a")), edges(clean.graph("a")));
    assert_eq!(edges(timed.graph("a")), edges(clean.graph("a")));
}

#[test]
fn session_bound_replies_retire_on_expiry_edit_persona_switch_and_forget() {
    let chat = "00000000-0000-0000-0000-000000000938";
    for action in ["expired", "edited", "switched", "forgotten"] {
        let mut a = Archive::default();
        let dm = |ts, author, text| Message {
            group_id: None,
            ..say(ts, author, text)
        };
        a.insert(chat, dm(1, chat, "independent"));
        a.graph(chat).transcripts.remember(chat, "origin-938");
        let bot = &bot_identity().0;
        a.insert(chat, dm(2, bot, "private excerpt"));
        a.insert(chat, dm(3, bot, "another excerpt"));
        let worker = crate::agent::Job::new(chat, i64::MAX);
        assert!(a
            .graph(chat)
            .spoken_by(&[bot], retention::now(), 10)
            .is_empty());
        match action {
            "expired" => {
                let until = retention::now() + 60_000;
                a.graph(chat).bound_session(until);
                assert_eq!(a.expire(until), [chat]);
            }
            "edited" => assert!(a.change(chat, Change::Edit(quote(2, bot), "edited copy".into()))),
            "switched" => a.switch_voice(chat),
            _ => a.forget(chat),
        }
        assert!(!worker.live());
        let g = a.graph(chat);
        assert_eq!(g.nodes.len(), 1);
        assert_eq!(g.message(1).text, "independent");
        assert_eq!(g.live(1), action != "forgotten");
        assert!(g.lookup(Some("excerpt"), 0).is_none());
        assert!(!g.transcripts.delegated());
    }
}

#[test]
fn delegated_followup_cannot_seed_a_durable_dm_copy_even_on_reaction() {
    let root = std::env::temp_dir().join(format!(
        "crawly-transient-{}-{}",
        std::process::id(),
        retention::now()
    ));
    let open = || Archive::open(Vault::new(&root.join("state"), "test-only", "account"));
    let chat = "00000000-0000-0000-0000-000000000910";
    let mut a = open();
    let mut rows = vec![];
    add(
        &mut a,
        chat,
        &mut rows,
        Message {
            group_id: None,
            ..say(1, chat, "independent")
        },
    );
    a.graph(chat).transcripts.remember(chat, "origin-910");
    add(
        &mut a,
        chat,
        &mut rows,
        Message {
            group_id: None,
            ..say(2, &bot_identity().0, "call excerpt")
        },
    );
    a.graph(chat).absorb(
        &json!({"claims":[claim(2,"self","call excerpt")]}).to_string(),
        &rows,
    );
    a.react(&crate::channel::Reaction {
        chat: chat.into(),
        target_timestamp: 2,
        emoji: "+".into(),
        remove: false,
        by: chat.into(),
        by_name: None,
    });
    assert!(a.graph(chat).lookup(Some("excerpt"), 0).is_some());
    assert_eq!(open().graph(chat).nodes.len(), 1);
    crate::call::invalidate_request("origin-910", None);
    assert_eq!(a.expire(retention::now()), [chat]);
    let g = a.graph(chat);
    assert!(g.lookup(Some("excerpt"), 0).is_none());
    assert_eq!(g.message(1).text, "independent");
    assert!(g.knowledge.claims.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn timed_inputs_cannot_seed_persistent_hints_or_stale_pages() {
    let root = std::env::temp_dir().join(format!(
        "crawly-timed-hints-{}-{}",
        std::process::id(),
        retention::now()
    ));
    let open = || Archive::open(Vault::new(&root.join("state"), "test-only", "account"));
    let mut a = open();
    let mut rows = vec![];
    let t = retention::now();
    add(&mut a, "a", &mut rows, say(t - 100, "x", "permanent"));
    add(
        &mut a,
        "a",
        &mut rows,
        Message {
            ttl: Some(60),
            ..say(t, "y", "temporary")
        },
    );
    let hints=json!({"claims":[claim(1,"self","permanent"),claim(2,"self","temporary")],"links":[[2,"supersedes",1]],"topics":[[1,"secretalias"]]}).to_string();
    let query = json!({"kind":"view"});
    a.graph("a").absorb(&hints, &rows);
    assert!(a
        .graph("a")
        .reflect_query(&query, 0)
        .unwrap()
        .contains("temporary"));
    drop(a);
    let mut a = open();
    assert!(a.graph("a").reflect_query(&query, 0).is_none());
    a.graph("a").absorb(&hints, &rows);
    a.reflect();
    a.expire(t + 60_000);
    let g = a.graph("a");
    assert!(g.reflect_query(&query, 0).is_none());
    assert!(g.lookup(Some("secretalias"), 0).is_none());
    assert!(!g.outline(None, 0).unwrap().contains("temporary"));
    assert!(g.outline(Some(0), 1).is_none());
    assert!(g.links.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn outline_expands_across_levels_and_invalidates_every_ancestor() {
    let mut a = Archive::default();
    for n in 1..=270 {
        a.insert("a", say(n, "x", &format!("record {n}.")));
    }
    for _ in 0..15 {
        a.reflect();
    }
    let g = a.graph("a");
    assert!(g
        .outline(None, 0)
        .unwrap()
        .contains("Expand level 2 page 2"));
    assert!(g
        .outline(Some(2), 1)
        .unwrap()
        .contains("Expand level 1 page 17"));
    assert!(g
        .outline(Some(1), 16)
        .unwrap()
        .contains("Expand level 0 page 257"));
    assert!(g.outline(Some(0), 256).unwrap().contains("record 257."));
    assert!(g.outline(Some(3), usize::MAX).is_none());
    assert!(a.change("a", Change::Delete(quote(257, "x"))));
    assert!(a.change("a", Change::Edit(quote(270, "x"), "new endpoint".into())));
    a.reflect();
    let outline = a.graph("a").outline(None, 0).unwrap();
    assert!(!outline.contains("record 257.") && !outline.contains("record 270."));
    assert!(outline.contains("new endpoint"));
    a.forget("a");
    a.reflect();
    assert!(a.graph("a").outline(None, 0).is_none());
}

#[test]
fn provider_sees_historical_voice_as_evidence_not_an_assistant_example() {
    let mut a = Archive::default();
    let bot = &crate::bot_identity().0;
    a.insert(
        "a",
        Message {
            character: Some("Lighthouse".into()),
            ..say(1, bot, "I keep the old beacon.")
        },
    );
    a.switch_voice("a");
    a.insert(
        "a",
        Message {
            character: Some("Pilot".into()),
            ..say(2, bot, "I fly the plane.")
        },
    );
    a.insert("a", say(3, "opaque-account", "+1 202 555 0143"));
    let mut rows = vec![];
    let g = a.graph("a");
    g.restore_recent(&mut rows, &[]);
    let wire = crate::webui::completion_body("pinned", &rows, None);
    let v: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(v["model"], "pinned");
    assert_eq!(v["provider"]["zdr"], true);
    assert_eq!(v["provider"]["data_collection"], "deny");
    assert!(
        !wire.contains("opaque-account") && !wire.contains("555") && !wire.contains("\"pins\"")
    );
    assert_eq!(v["messages"][0]["role"], "system");
    assert_eq!(v["messages"][1]["role"], "user");
    assert!(rows[0].content.contains("Lighthouse") && rows[0].content.contains("previous voice"));
    assert!(rows[1].content.contains("Pilot") && rows[1].content.contains("p0"));
    assert!(v["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("Pilot"));
    assert_eq!(v["messages"][2]["role"], "assistant");
    assert_eq!(v["messages"][2]["content"], "I fly the plane.");
}

#[test]
fn a_correction_follows_the_branch_it_answers() {
    let mut a = Archive::default();
    a.insert("a", say(1, "x", "The south hall opens at four."));
    a.insert("a", say(2, "y", "The west hall opens at eight."));
    a.insert(
        "a",
        Message {
            quote: Some(quote(1, "x")),
            ..say(3, "x", "Five instead.")
        },
    );
    let g = a.graph("a");
    assert!(g.recall("south hall", &[]).contains(&3));
    assert!(!g.recall("west hall", &[]).contains(&3));
    assert!(g.recall("west hall", &[1]).contains(&3));
}

#[test]
fn complete_topic_precedes_a_shared_context_of_partial_matches() {
    let mut a = Archive::default();
    for (i, text) in [
        "The amber ferry will use a new gate.",
        "The train leaves from gate nine.",
        "The amber lamp is broken.",
        "We need a new ferry timetable.",
        "Can you find the train timetable?",
        "Other topic entirely.",
    ]
    .into_iter()
    .enumerate()
    {
        a.insert("a", say(i as i64 + 1, "x", text));
    }
    a.insert(
        "a",
        Message {
            quote: Some(quote(1, "x")),
            ..say(7, "x", "Make that seven.")
        },
    );
    let g = a.graph("a");
    let train = g.recall("train gate", &[]);
    assert_eq!(train.first(), Some(&2));
    assert!(!train.contains(&7));
    assert_eq!(&g.recall("amber ferry", &[])[..2], &[1, 7]);
}

#[test]
fn transient_expiry_drops_a_held_draft_without_erasing_the_signal_target() {
    let mut a = Archive::default();
    let msg = say(1, "x", "Still here.");
    a.insert("a", msg.clone());
    let mut turn = crate::conversation::Pending::default();
    turn.push(msg, true);
    turn.draft = Some("Based on an expired call".into());
    turn.dirty = false;
    let now = retention::now();
    a.graph("a").bound_session(now + 100);
    a.graph("a").bound_session(i64::MAX);
    assert!(a.expire(now).is_empty());
    assert_eq!(a.expire(now + 100), ["a"]);
    assert!(turn.refresh(a.graph("a")));
    assert!(turn.dirty && turn.draft.is_none());
    assert_eq!(turn.target().text, "Still here.");
    assert_eq!(a.graph("a").deadline(), i64::MAX);
}

#[test]
fn shared_context_can_bridge_a_vocabulary_change_but_disappears_on_deletion() {
    let mut a = Archive::default();
    for (i, text) in [
        "automobile gearbox",
        "gearbox repairs at Dunwich",
        "brown boots",
        "rail platform",
        "train fares",
        "weather forecast",
    ]
    .iter()
    .enumerate()
    {
        a.insert("a", say(i as i64 + 1, "x", text));
    }
    let g = a.graph("a");
    // Isolate distributional expansion from the independent graph walk.
    g.links.clear();
    assert_eq!(g.recall("automobile", &[]), [1, 2]);
    a.change("a", Change::Delete(quote(1, "x")));
    assert!(a.graph("a").recall("automobile", &[]).is_empty());
}

#[test]
#[ignore = "requires pinned local MEMORY_MODEL_DIR"]
fn multilingual_graph_follows_originals() {
    crate::semantic::start();
    let mut a = Archive::default();
    let who = "00000000-0000-0000-0000-0000000000aa";
    let other = "00000000-0000-0000-0000-0000000000bb";
    for (i, (sender, text)) in [
        (who, "Můj pes se ztratil v lese."),
        (other, "My dog got lost in the woods."),
        (who, "I prefer a short answer without extra details."),
        (who, "Please get straight to the point in a sentence."),
        (other, "What's happening?"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut m = say((i as i64 + 1) * 3_600_000, sender, text);
        m.profile_labels(&Default::default());
        a.insert("a", m);
    }
    while a.graph("a").knowledge.semantic.busy() {
        a.reflect();
    }
    let g = a.graph("a");
    let edge = g
        .topology(retention::now())
        .edges
        .into_iter()
        .find(|e| e.a == 0 && e.b == 1)
        .unwrap();
    assert!(edge.semantic > 0.64);
    assert_eq!(edge.weight, g.connection(1, 2).1);
    assert!(g.nearest(&HashSet::from([1])).iter().any(|e| e.0 == 2));
    let hints = |g: &Graph, id| g.working(&[g.message(id)], &g.nodes.keys().copied().collect());
    assert!(hints(g, 4).contains("MsgRef3, MsgRef4"));
    assert!(hints(g, 5).is_empty());
    assert!(a.graph("b").lookup(Some("lost puppy"), 0).is_none());
    a.change("a", Change::Delete(quote(3 * 3_600_000, who)));
    assert!(hints(a.graph("a"), 4).is_empty());
    a.change(
        "a",
        Change::Edit(quote(3_600_000, who), "A red clock.".into()),
    );
    assert_eq!(a.graph("a").knowledge.semantic.strength(1, 2), 0.);
    a.forget("a");
    a.reflect();
    assert!(!a.graph("a").knowledge.semantic.busy());
    assert!(a.graph("a").lookup(Some("lost puppy"), 0).is_none());
}

fn bridge_fixture(rows: &[(&str, usize)]) -> Archive {
    use crate::semantic::replay::author;
    let mut a = Archive::default();
    for (i, &(text, parent)) in rows.iter().enumerate() {
        let id = i + 1;
        let mut m = say(id as i64, author(id), text);
        m.profile_labels(&Default::default());
        if parent > 0 {
            m.quote = Some(quote(parent as i64, author(parent)));
        }
        a.insert("a", m);
    }
    while a.graph("a").knowledge.semantic.busy() {
        a.reflect();
    }
    a
}

#[test]
fn bridge_retraction_includes_connectors_and_cannot_cross_chats_or_forget() {
    use crate::semantic::{
        replay::{author, geometry},
        Method,
    };
    let fixture = || {
        let mut a = bridge_fixture(&[
            ("ferry", 0),
            ("shuttle", 1),
            ("route", 2),
            ("ferry shuttle price", 3),
        ]);
        let g = a.graph("a");
        g.knowledge.semantic = geometry();
        g.rebuild_bridges(Method::Validated);
        a
    };
    let links = |g: &Graph| g.knowledge.bridges.candidates([1, 2], |id| g.live(id));
    let mut a = fixture();
    assert_eq!(links(a.graph("a")), vec![4]);
    let mut wrong = say(4, author(4), "ferry shuttle price");
    wrong.group_id = Some("other".into());
    wrong.quote = Some(quote(3, author(3)));
    wrong.profile_labels(&Default::default());
    a.insert("other", wrong);
    assert!(links(a.graph("other")).is_empty());
    a.change("a", Change::Delete(quote(3, author(3))));
    assert!(links(a.graph("a")).is_empty());
    assert_eq!(a.graph("a").parent(4), None);
    assert_eq!(a.graph("other").nodes.len(), 1);
    let mut a = fixture();
    a.change(
        "a",
        Change::Edit(quote(4, author(4)), "unrelated change".into()),
    );
    assert!(links(a.graph("a")).is_empty());
    let mut a = fixture();
    a.forget("a");
    assert!(links(a.graph("a")).is_empty());
    let mut restore = say(5, author(5), "look again");
    restore.quote = Some(quote(4, author(4)));
    a.insert("a", restore);
    let g = a.graph("a");
    assert!(g.live(4));
    g.knowledge.semantic = geometry();
    g.rebuild_bridges(Method::Validated);
    assert!(links(g).is_empty());
    let mut a = fixture();
    let g = a.graph("a");
    g.nodes.get_mut(&3).unwrap().ttl = Some(1);
    g.deadlines.insert((1003, 3));
    assert!(links(g).is_empty());
    a.expire(retention::now());
    assert!(links(a.graph("a")).is_empty());
}

#[test]
#[ignore = "pinned MEMORY_MODEL_DIR"]
fn multilingual_bridge_requires_the_actual_signal_path() {
    use crate::semantic::replay::{author, CASES};
    crate::semantic::start();
    let mut promoted = 0;
    for (texts, _, _) in CASES {
        let mut rows: Vec<_> = texts.into_iter().zip([0, 1, 1, 2, 2, 5, 1, 2]).collect();
        rows.push((texts[5], 0));
        let mut a = bridge_fixture(&rows);
        let links = |g: &Graph| g.knowledge.bridges.candidates([1, 2], |id| g.live(id));
        let hits = links(a.graph("a"));
        assert!(!hits.contains(&9));
        promoted += usize::from(hits.contains(&6));
        a.change("a", Change::Delete(quote(5, author(5))));
        assert!(!links(a.graph("a")).contains(&6));
        let g = a.graph("a");
        g.nodes.get_mut(&6).unwrap().quote = Some(quote(2, author(1)));
        g.rebuild_bridges(crate::semantic::Method::Validated);
        assert!(!links(g).contains(&6));
    }
    assert!(promoted > 0);
}

#[test]
#[ignore = "pinned MEMORY_MODEL_DIR and synthetic CPU llama-server on localhost:19785"]
fn bridge_replay() {
    crate::semantic::replay::compare(
        bridge_fixture,
        |a, method, question| {
            let g = a.graph("a");
            g.rebuild_bridges(method);
            (
                g.knowledge.bridges.candidates([1, 2], |id| g.live(id)),
                g.recall(question, &[1, 2]),
            )
        },
        |body| {
            let (status, response) = crate::http::http_post_with_auth(
                "127.0.0.1",
                19785,
                "/v1/chat/completions",
                body,
                None,
            )
            .unwrap();
            assert_eq!(status, 200);
            serde_json::from_str(&response).unwrap()
        },
    );
}

/// Matched budgets: top three originals and the same model, prompt, context,
/// sampling and output cap. Deliberately small, diagnostic, not a leaderboard.
#[test]
#[ignore = "synthetic local Ollama retrieval replay"]
fn retrieval_replay() {
    crate::semantic::start();
    let mut a = Archive::default();
    let mut history = vec![];
    let sources = [
        ("Noor", "The amber ferry will use a new gate.", 0),
        ("Mira", "The train leaves from gate nine.", 0),
        ("Noor", "Correction: use seven.", 1),
        ("Ivo", "I packed the maps in the purple bag.", 0),
        ("Mira", "The mailbox key is in the oak drawer.", 0),
        ("Noor", "My automobile needs a gearbox.", 0),
        ("Noor", "The gearbox workshop is in Dunwich.", 0),
        ("Ivo", "We booked the alpine lodge.", 0),
        ("Ivo", "Its check-in code is saffron.", 8),
        ("Noor", "We can meet on Friday for tennis.", 0),
        ("Noor", "Make that Sunday instead.", 10),
        ("Mira", "The robot project is named Lantern.", 0),
        ("Mira", "The amber lamp is broken.", 0),
        ("Ivo", "I need a new ferry timetable.", 0),
        ("Noor", "Can you find the train timetable?", 0),
        ("Mira", "The tickets are in the green folder.", 0),
        ("Noor", "The theatre tickets are nonrefundable.", 0),
        ("Mira", "I prefer coffee to tea.", 0),
    ];
    for (i, (author, text, parent)) in sources.iter().copied().enumerate() {
        let mut m = say(i as i64 + 1, author, text);
        m.sender_name = Some(author.into());
        if parent != 0 {
            m.quote = Some(quote(parent as i64, sources[parent - 1].0));
        }
        add(&mut a, "a", &mut history, m);
    }
    while a.graph("a").knowledge.semantic.busy() {
        a.reflect();
    }
    let g = a.graph("a");
    let questions = [
        (
            "amber ferry",
            "Which gate did Noor settle on for the amber ferry? Spell the number out.",
            "seven",
            3,
        ),
        (
            "train gate",
            "Which gate for the train? Spell the number out.",
            "nine",
            2,
        ),
        (
            "packed maps",
            "What colour is the bag holding the maps?",
            "purple",
            4,
        ),
        (
            "mailbox",
            "Which wood is the drawer holding the mailbox key made from?",
            "oak",
            5,
        ),
        (
            "automobile",
            "In what town is the workshop for Noor's automobile?",
            "Dunwich",
            7,
        ),
        (
            "alpine lodge",
            "What is the code for the alpine lodge?",
            "saffron",
            9,
        ),
        (
            "tennis",
            "What is the updated day for tennis?",
            "Sunday",
            11,
        ),
        (
            "robot",
            "What is the name of the robot project?",
            "Lantern",
            12,
        ),
        (
            "tickets",
            "What colour folder holds the tickets?",
            "green",
            16,
        ),
        ("Mira tea", "What does Mira prefer to tea?", "coffee", 18),
    ];
    for variant in ["keyword", "link-builder", "hybrid"] {
        let mut hits = 0;
        let mut correct = 0;
        let mut tokens = 0;
        let mut elapsed = 0;
        let mut retrieval = 0;
        for (topic, question, answer, source) in questions {
            let start = std::time::Instant::now();
            let ranked = match variant {
                "keyword" => {
                    let mut scores = BTreeMap::new();
                    for term in topic.to_lowercase().split_whitespace() {
                        for (i, (_, text, _)) in sources.iter().enumerate() {
                            if text
                                .to_lowercase()
                                .split(|c: char| !c.is_alphanumeric())
                                .any(|w| w == term)
                            {
                                *scores.entry(i + 1).or_insert(0) += 1;
                            }
                        }
                    }
                    let mut items: Vec<_> = scores.into_iter().collect();
                    items.sort_by_key(|(id, score)| Reverse((*score, *id)));
                    items.into_iter().map(|(id, _)| id).collect()
                }
                "link-builder" => g
                    .matches(
                        &Message {
                            text: topic.into(),
                            ..Default::default()
                        },
                        usize::MAX - 1,
                        true,
                    )
                    .into_iter()
                    .map(|x| x.0)
                    .collect(),
                _ => g.recall(topic, &[]),
            };
            retrieval += start.elapsed().as_micros();
            let mut ids: Vec<_> = ranked.into_iter().take(3).collect();
            if variant == "hybrid" {
                println!("  {topic}: ranked={ids:?} support={source}");
            }
            ids.sort_unstable();
            hits += usize::from(ids.contains(&source));
            let evidence = ids
                .iter()
                .map(|&id| g.line(&g.message(id)))
                .collect::<Vec<_>>()
                .join("\n");
            let request = json!({"model":"dolphin3:latest","stream":false,"messages":[
                {"role":"system","content":"Use only the supplied messages. Respect reply links and corrections. Answer in one word or say unknown."},
                {"role":"user","content":format!("{evidence}\n{question}")}
            ],"options":{"seed":73,"temperature":0.0,"num_ctx":4096,"num_predict":16}});
            let (status, body) = crate::http::http_post_with_auth(
                "127.0.0.1",
                11434,
                "/api/chat",
                &request.to_string(),
                None,
            )
            .unwrap();
            assert_eq!(status, 200);
            let v: Value = serde_json::from_str(&body).unwrap();
            tokens += v["prompt_eval_count"].as_u64().unwrap();
            elapsed += v["total_duration"].as_u64().unwrap();
            let response = v["message"]["content"].as_str().unwrap();
            correct += usize::from(
                response
                    .trim_matches(|c: char| !c.is_alphanumeric())
                    .eq_ignore_ascii_case(answer),
            );
        }
        println!("{variant}: n={} hit@3={hits} exact={correct} prompt_eval={tokens} retrieval_us={retrieval} ollama_ms={}",questions.len(),elapsed/1_000_000);
    }
}
