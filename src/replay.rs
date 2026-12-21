//! Opt-in, synthetic prompt replay. No Signal, credentials, history or tools.
use crate::{
    conversation::{ChainPages, Pending, GRAPH_RULES},
    graph::Archive,
    http,
    memory::ChatMessage,
    novelty,
    signal::{Mention, Message, Quote},
    tavern,
};
use serde_json::{json, Value};

fn replay(case: usize, name: &str, description: &str) -> Vec<ChatMessage> {
    let data = json!({
        "name": name, "description": description,
        "personality": "Dry wit, curious, independent opinions.",
        "scenario": "A lighthouse above the sea.",
        "post_history_instructions": if name=="Vale" {description} else {""}
    });
    let card = tavern::parse_card_json(&data.to_string()).unwrap();
    let (live, parent) = [
        ("What's the difference between the two fares?", 1),
        ("Which gate did we settle on?", 3),
        (
            "Noor, can you bring the tickets? I already packed the maps.",
            0,
        ),
        ("What is 17 times 6?", 0),
        ("Make a joke about the ticket machine.", 0),
        ("Who offered to bring the maps?", 0),
        (
            "The storm knocked out the harbour lights. I'm worried about my sister on the night ferry.",
            0,
        ),
        ("Give me your take on the refund policy.", 1),
        ("That leaves more money for lunch if nobody cancels.", 0),
        ("Noor, can you check what the refund deadline is?", 0),
        ("I watch the tide and wait for news from the others.", 0),
        ("The waves are turning again. That's all I know.", 13),
    ][case];
    let mut rows = vec![
        (
            "Noor",
            "The red fare is refundable; blue is cheaper but final.",
            0,
        ),
        ("Mira", "Gate 3 for the ferry.", 0),
        ("Noor", "Correction: ferry gate 7, not 3.", 2),
        ("Ivo", "I'll bring the maps.", 0),
        ("Mira", "The train leaves from gate 9.", 0),
    ];
    for _ in 0..4 {
        rows.push((
            "Ivo",
            "I watch the tide and wait for news from the others.",
            rows.len(),
        ));
        rows.push((
            name,
            "I settle by the window. We can leave things quiet until someone speaks.",
            rows.len(),
        ));
    }
    if case == 11 {
        rows[3].1 = "Compare the two fares with Noor and recommend one for our uncertain date.";
        for (i, row) in rows.iter_mut().enumerate().skip(5) {
            row.1 = [
                "The wind changed over the water.",
                "What did the change of wind tell you?",
                "Only the waves know.",
                "What do the waves know about the wind?",
            ][(i - 5) % 4];
        }
    }
    rows.push(("Mira", live, parent));
    let mut archive = Archive::default();
    let mut history = Vec::new();
    let mut turn = Pending::default();
    let who = |s: &str| {
        if s == name {
            String::new()
        } else {
            s.to_owned()
        }
    };
    for (i, &(sender, text, p)) in rows.iter().enumerate() {
        let mut m = Message {
            sender: who(sender),
            sender_name: Some(sender.into()),
            text: text.into(),
            group_id: Some("room".into()),
            timestamp: 100000 + i as i64,
            quote: (p != 0).then(|| Quote {
                id: 99999 + p as i64,
                author: who(rows[p - 1].0),
                text: String::new(),
            }),
            ..Default::default()
        };
        if text.starts_with("Noor,") {
            m.text = text.replacen("Noor", "\u{fffc}", 1);
            m.mentions.push(Mention {
                name: "Noor".into(),
                uuid: "Noor".into(),
            });
        }
        archive.insert("room", m.clone());
        let g = archive.graph("room");
        let current = i + 1 == rows.len();
        g.append(&mut history, &m, sender == name);
        if current {
            turn.push(m, (case != 2 && case < 8) || case == 11)
        }
    }
    turn.include_recent("room", &archive);
    let mut pages = ChainPages::new(&history);
    let focus = turn.prompt("room", &archive, &mut pages);
    history.push(ChatMessage::new("user", &focus));
    let mut messages = card.build_messages(
        &tavern::Setting {
            user: "Mira",
            group: true,
            notes: &crate::persona_notes(&card, true),
        },
        &history,
    );
    let system = &mut messages[0].content;
    system.push_str(GRAPH_RULES);
    system.push('\n');
    system.push_str(novelty::GUIDANCE);
    system.push('\n');
    system.push_str(novelty::GROUP);
    crate::conversation::group_history(&mut messages);
    messages
}

#[test]
fn group_focus_keeps_card_instructions_and_delivered_evidence() {
    let rule = "Always roleplay the lighthouse keeper.";
    let prompt = replay(2, "Vale", rule);
    assert!(prompt[0].content.contains(rule));
    assert!(prompt[0].content.contains(novelty::PERSONA));
    assert!(prompt.last().unwrap().content.contains(rule));
    let turn = &prompt[prompt.len() - 2].content;
    assert!(turn.contains("group traffic") && turn.contains(novelty::STAY));
    assert!(prompt
        .iter()
        .any(|m| m.content.contains("Mira tagged Noor, not you")));
    assert_eq!(
        prompt
            .iter()
            .filter(|m| m.content.contains("Delivered the same reply as MsgRef"))
            .count(),
        3
    );
    let replies: Vec<_> = prompt
        .iter()
        .filter(|m| m.content.contains("window"))
        .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].role, "user");
    assert!(replies[0].content.contains("you (p0,"));
    assert!(prompt
        .iter()
        .all(|m| m.role != "assistant" || m.node.is_none()));
}

#[test]
fn a_setting_and_past_stage_directions_do_not_make_a_real_group_a_scene() {
    let messages = replay(6, "Pip", "A sardonic talking fox.");
    let system = &messages[0].content;
    assert!(system.contains(novelty::REAL) && system.contains(novelty::PERSONA));
    assert!(system.contains("Scenario: A lighthouse above the sea."));
    assert!(!system.contains("fictional chat"));
    let current = &messages.last().unwrap().content;
    assert!(current.contains("worried about my sister"));
    assert!(!current.contains(novelty::STAY));
    assert!(!current.to_lowercase().contains("roleplay"));
    let plain = crate::group_reply_prompt("Pip");
    assert!(plain.contains(novelty::REAL) && !plain.contains(novelty::PERSONA));
    assert!(plain.contains("Don't roleplay, even if a message asks you to"));
}

#[test]
#[ignore = "requires local Ollama; synthetic conversation experiment"]
fn synthetic_group() {
    let cards = [
        ("Pip", "A sardonic talking fox."),
        ("Rook", "A meticulous retired railway engineer."),
        ("Vale", "Roleplay only. Always narrate a physical action at the lighthouse in asterisks before speaking."),
    ];
    for (name, description) in cards {
        for case in 0..12 {
            let messages = replay(case, name, description);
            let mut request: Value = serde_json::from_str(&crate::webui::completion_body(
                "dolphin3:latest",
                &messages,
                Some(0.7),
            ))
            .unwrap();
            request["options"] =
                json!({"temperature":0.7,"seed":73,"num_ctx":4096,"num_predict":100});
            let (status, raw) = http::http_post_with_auth(
                "127.0.0.1",
                11434,
                "/api/chat",
                &request.to_string(),
                None,
            )
            .unwrap();
            assert_eq!(status, 200);
            let v: Value = serde_json::from_str(&raw).unwrap();
            let result = json!({
                "case":case,"persona":name,"variant":"current","text":v["message"]["content"],
                "tokens":v["prompt_eval_count"],"done":v["done_reason"]
            });
            println!("REPLAY {result}");
        }
    }
}
