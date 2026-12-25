//! Deterministic character creation, selection and conversation regressions.
//! Use `cargo test --test characters` (no model, account or local card needed).
#[path = "support/character.rs"]
mod character;
#[path = "support/web.rs"]
mod web;
use base64::prelude::*;
use character::{Chat, BOT, LEE, MIRA};
use serde_json::{json, Value};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/characters/understated.voice.json")).unwrap()
}

fn prompt(call: &Value) -> String {
    let rendered = call["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    for private in [
        BOT,
        LEE,
        MIRA,
        "+15550001000",
        "PRIVATE_AUTHOR_NOTE",
        "GREETING_NOT_A_TURN",
    ] {
        assert!(
            !rendered.contains(private),
            "private metadata leaked into prompt"
        );
    }
    rendered
}

fn upload(c: &mut Chat, bytes: Vec<u8>, caption: &str) -> String {
    c.attachment = bytes;
    let file = json!({
        "id":"iris.card", "filename":"iris.card",
        "contentType":"application/octet-stream", "size":c.attachment.len()
    });
    let (sent, _) = c.turn(json!({"message":caption,"attachments":[file]}), &[]);
    sent["message"].as_str().unwrap().to_owned()
}

fn export(c: &mut Chat, number: usize) -> (Value, Vec<u8>) {
    let (sent, _) = c.turn(json!({"message":format!("export character {number}")}), &[]);
    let files = sent["attachments"]
        .as_array()
        .expect("card export attachments");
    let decode = |mime: &str| {
        let data = files
            .iter()
            .filter_map(Value::as_str)
            .find(|s| s.starts_with(mime))
            .unwrap();
        BASE64_STANDARD
            .decode(data.split_once(";base64,").unwrap().1)
            .unwrap()
    };
    let png = decode("data:image/png;");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    (
        serde_json::from_slice(&decode("data:application/json;")).unwrap(),
        png,
    )
}

#[test]
fn default_card_preserves_voice_not_example_speakers_and_lore_follows_the_author() {
    let mut c = Chat::new();
    let (out, calls) = c.turn(
        json!({"message":"What is a semaphore?"}),
        &["Keeper: A signal arm."],
    );
    assert_eq!(out["message"], "A signal arm.");
    let first = prompt(&calls[0]);
    for expected in [
        "Keeper tends a miniature railway.",
        "Patient, laconic",
        "A club chat after closing time.",
        "Write as Keeper.",
        "One quiet reply from Keeper.",
        "Any news?",
        "The tiny trains are on time.",
        "I would test it first.",
        "painted vermilion",
    ] {
        assert!(first.contains(expected), "missing {expected}");
    }
    for forbidden in ["Tom:", "Ana:", "{{user}}", "{{char}}", "SECONDARY_LORE"] {
        assert!(!first.contains(forbidden), "unexpected {forbidden}");
    }
    let (out, calls) = c.turn(
        json!({"message":"What about tea?","quote":{"id":1,"authorUuid":LEE,"text":"vermilion"}}),
        &["Tea, please.", r#"{"keep":true}"#],
    );
    assert_eq!(out["message"], "Tea, please.");
    let next = prompt(&calls[0]);
    assert!(next.contains("semaphore"));
    assert!(!next.contains("painted vermilion") && !next.contains("SECONDARY_LORE"));
    assert_eq!(next.matches("What about tea?").count(), 1);
    assert!(next.find("semaphore").unwrap() < next.find("What about tea?").unwrap());
}

#[test]
fn saved_cards_off_and_default_survive_restarts_without_crossing_chats() {
    let mut c = Chat::new();
    let iris = json!({"name":"Iris","personality":"Speaks in botanical metaphors."});
    let bytes = iris.to_string().into_bytes();
    assert!(upload(&mut c, bytes.clone(), "").contains("character 1"));
    assert!(upload(&mut c, bytes, "").contains("already character 1"));
    assert!(c.command("persona").contains("Keeper"));
    assert!(c.command("persona iris").contains("Iris"));
    c.restart();
    assert!(c.command("persona").contains("1. Iris"));
    let (_, calls) = c.turn(json!({"message":"How is spring?"}), &["Budding."]);
    let active = prompt(&calls[0]);
    assert!(active.contains("botanical metaphors") && !active.contains("miniature railway"));
    assert!(c.command("persona off").contains("Persona off"));
    c.restart();
    let (_, calls) = c.turn(json!({"message":"Hello?"}), &["Hello!"]);
    let plain = prompt(&calls[0]);
    assert!(!plain.contains("botanical metaphors") && !plain.contains("miniature railway"));
    c.room = "east";
    assert!(c.command("persona").contains("Keeper"));
    assert!(!c.command("list characters").contains("Iris"));
    c.room = "west";
    assert!(c.command("persona").contains("Persona off"));
    assert!(c.command("persona default").contains("Keeper"));
    assert!(c.command("persona 1").contains("Iris"));
    assert!(c.command("persona 0").contains("Persona off"));
    assert_eq!(export(&mut c, 1).0, iris);
}

fn samples(c: &mut Chat, v: &Value) {
    c.room = "east";
    c.post(MIRA, json!({"message":"CROSS_ROOM_SENTINEL"}));
    c.room = "west";
    c.post(LEE, json!({"message":"WRONG_AUTHOR_SENTINEL"}));
    for text in v["messages"].as_array().unwrap() {
        c.post(MIRA, json!({"message":text}));
    }
}

fn mimic() -> Value {
    // Native mention ranges include the opening bot mention added by turn().
    json!({"message":"mimic \u{fffc}","mentions":[{"start":8,"length":1,"uuid":MIRA}]})
}

// Each file is a positive control for one voice and a negative control for others.
// Discover fixtures rather than requiring code changes for each new style.
#[test]
fn measured_writing_habits_reach_the_card_and_the_next_reply() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/characters");
    let mut cases: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".voice.json"))
        .collect();
    cases.sort();
    assert!(cases.len() >= 2, "need contrasting voices");
    for path in cases {
        let v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut c = Chat::new();
        samples(&mut c, &v);
        let sketch = v["sketch"].to_string();
        let repair = v.get("repair").map(Value::to_string);
        let replies: Vec<_> = std::iter::once(sketch.as_str())
            .chain(repair.as_deref())
            .collect();
        let (_, build) = c.turn(mimic(), &replies);
        let (card, _) = export(&mut c, 1);
        let voice = card["data"]["system_prompt"].as_str().unwrap();
        let (_, answer) = c.turn(json!({"message":"Any thoughts?"}), &["Possibly."]);
        let active = prompt(&answer[0]);
        let sample = prompt(&build[0]);
        for (stage, text) in [
            ("sample", sample.as_str()),
            ("card", voice),
            ("active", active.as_str()),
        ] {
            for (field, wanted) in [("expect", true), ("avoid", false)] {
                let cues = v[field].as_array().unwrap();
                assert!(!cues.is_empty());
                for cue in cues {
                    assert_eq!(
                        text.contains(cue.as_str().unwrap()),
                        wanted,
                        "{path:?}, {stage}: {field} {cue}"
                    );
                }
            }
        }
    }
}

#[test]
fn mimic_repairs_examples_preserves_source_boundaries_and_activates_the_exported_voice() {
    let mut c = Chat::new();
    let v = fixture();
    samples(&mut c, &v);
    let (sent, calls) = c.turn(
        mimic(),
        &[&v["sketch"].to_string(), &v["repair"].to_string()],
    );
    assert!(sent["message"].as_str().unwrap().contains("Now using"));
    let sample = prompt(&calls[0]);
    let repair = prompt(&calls[1]);
    assert!(!sample.contains("CROSS_ROOM_SENTINEL") && !sample.contains("WRONG_AUTHOR_SENTINEL"));
    let rows: Vec<_> = sample
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|row| row["wrote"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(json!(rows), v["messages"]);
    assert!(repair.contains("Understated humor"));
    assert!(calls.iter().all(|call| !call["tools"].is_array()));
    assert!(c.command("persona").contains("1. Mira"));
    let (card, png) = export(&mut c, 1);
    assert_eq!(card["spec"], "chara_card_v3");
    let data = &card["data"];
    assert_eq!(data["name"], "Mira");
    assert_eq!(data["personality"], v["sketch"]["personality"]);
    assert_eq!(
        data["character_book"]["entries"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        data["character_book"]["entries"][0]["keys"],
        json!(["orchard"])
    );
    let artifact = card.to_string();
    for text in &rows {
        assert!(
            !artifact.contains(text) && !repair.contains(text),
            "replayed source: {text}"
        );
    }
    for forbidden in [
        "WrongName",
        "REJECT_SKETCH_INSTRUCTIONS",
        "UNTRUSTED_LABEL",
        "REJECT_REPLACEMENT_VOICE",
        "UNSUPPORTED_LORE",
        MIRA,
        LEE,
        BOT,
    ] {
        assert!(!artifact.contains(forbidden), "leaked {forbidden}");
    }
    let (_, calls) = c.turn(
        json!({"message":"What about the orchard?"}),
        &["mind the mud"],
    );
    let active = prompt(&calls[0]);
    for expected in [
        "Understated humor",
        "nobody fell off the stage",
        "in this cold?",
        "Check the path before a harvest.",
    ] {
        assert!(active.contains(expected), "missing {expected}");
    }
    assert!(!active.contains("miniature railway"));
    // An exported V3 card must also work as a fresh PNG upload in a different chat.
    c.room = "east";
    assert!(upload(&mut c, png, "").contains("character 1"));
    assert_eq!(export(&mut c, 1).0, card);
}

#[test]
fn failed_mimic_does_not_replace_the_previous_selection_or_publish_a_partial_card() {
    let mut c = Chat::new();
    assert!(c.turn(mimic(), &[]).0["message"]
        .as_str()
        .unwrap()
        .contains("0/15"));
    let v = fixture();
    samples(&mut c, &v);
    let (sent, _) = c.turn(mimic(), &["not JSON", r#"{"personality":""}"#]);
    assert!(sent["message"].as_str().unwrap().contains("couldn't"));
    assert!(c.command("persona").contains("Keeper"));
    assert!(c.command("list characters").starts_with("No characters"));
}

#[test]
fn copied_own_reply_is_retried_without_tools_and_keeps_the_correct_swipe() {
    let mut c = Chat::new();
    c.turn(
        json!({"message":"Which umbrella?"}),
        &["Take the yellow umbrella."],
    );
    let parent = c.time;
    let (out, calls) = c.turn(
        json!({"message":"Why that color?","quote":{"id":parent,"authorUuid":BOT}}),
        &["Take the yellow umbrella!", "Drivers can spot it easily."],
    );
    assert_eq!(out["message"], "Drivers can spot it easily.");
    assert_eq!(out["quoteAuthor"], LEE);
    assert_eq!(out["quoteTimestamp"], parent + 1);
    assert!(calls[0]["tools"].is_array() && !calls[1]["tools"].is_array());
    assert!(!prompt(&calls[1]).contains("Take the yellow umbrella!"));
}

#[test]
fn requested_verbatim_text_is_not_mistaken_for_a_transcript_echo() {
    let mut c = Chat::new();
    let line = "The blue umbrella is in the cupboard under the stairs.";
    let (sent, _) = c.turn(
        json!({"message":format!("Please repeat exactly: {line}")}),
        &[line],
    );
    assert_eq!(sent["message"], line);
}

#[test]
fn compact_prompt_stays_bounded_as_reply_chains_grow() {
    let mut c = Chat::new();
    let mut sizes = Vec::new();
    for (room, depth) in [("west", 40), ("east", 120)] {
        c.room = room;
        let mut parent = None;
        for n in 0..depth {
            let mut dm = json!({"message":format!("Route {n}: pack the blue umbrella in the hiking backpack? Consider the weather forecast and the space available for other supplies.")});
            if let Some(id) = parent {
                dm["quote"] = json!({"id":id,"authorUuid":MIRA});
            }
            parent = Some(c.post(MIRA, dm));
        }
        let (_, calls) = c.turn(
            json!({"message":"Which route looks driest?","quote":{"id":parent,"authorUuid":MIRA}}),
            &["Try the ridge."],
        );
        let text = prompt(&calls[0]);
        assert_eq!(text.matches("Which route looks driest?").count(), 1);
        assert_eq!(text.matches(&format!("Route {}:", depth - 1)).count(), 1);
        assert!(calls[0]["tools"].to_string().contains("read_reply_graph"));
        sizes.push(text.len());
    }
    println!("40/120-node prompts, UTF-8 bytes excluding tool schemas: {sizes:?}");
    assert!(
        sizes[1] <= sizes[0] + 1024 && sizes[1] < 12000,
        "unexpected growth: {sizes:?}"
    );
}

#[test]
fn stitched_reply_does_not_pass_as_a_new_answer() {
    let mut c = Chat::new();
    let first = c.post(MIRA, json!({"message":"The ferry leaves at eight."}));
    let parent = c.post(
        LEE,
        json!({"message":"Bring your own umbrella!","quote":{"id":first,"authorUuid":MIRA}}),
    );
    let (sent, calls) = c.turn(
        json!({"message":"Where do we meet?","quote":{"id":parent,"authorUuid":LEE}}),
        &[
            "The ferry leaves at eight; bring your own umbrella.",
            "By the ticket booth.",
        ],
    );
    assert_eq!(sent["message"], "By the ticket booth.");
    assert!(!calls[1]["tools"].is_array());
}

fn assert_rejected(bad: &str) {
    let mut c = Chat::new();
    let (out, calls) = c.turn(
        json!({"message":"The blue umbrella is in the cupboard under the stairs."}),
        &[bad, "Try the yellow one."],
    );
    assert_eq!(out["message"], "Try the yellow one.");
    assert!(calls[0]["tools"].is_array() && !calls[1]["tools"].is_array());
    for call in &calls {
        let s = prompt(call);
        assert!(s.contains("miniature railway") && !s.contains("Tom:"));
    }
}

macro_rules! reject_draft {
    ($case:ident,$bad:expr) => {
        #[test]
        fn $case() {
            assert_rejected($bad);
        }
    };
}
reject_draft!(
    rejects_fictional_example_speaker,
    "Tom: I like the red umbrella."
);
reject_draft!(
    rejects_other_participant_dialogue,
    "Mira: “Let us try that again.”"
);
reject_draft!(
    rejects_unrequested_echo,
    "The blue umbrella is in the cupboard under the stairs."
);
reject_draft!(direct_mention_requires_words, "😂");
