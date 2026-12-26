//! Drive the real event loop against loopback Signal and Open WebUI fixtures.
//! No credentials, real accounts, model server or archive required.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    time::Duration,
};

const WHO: &str = "00000000-0000-4000-8000-000000000101";
const OTHER: &str = "00000000-0000-4000-8000-000000000102";
const ME: &str = "00000000-0000-4000-8000-000000000103";
const PEOPLE: &str = "A koho tady vlastně znáš?";
const REACTION: &str = "To mi připadá jako seznam skupin.";
const BEHAVIOR: &str = "A proč v těch skupinách jsi, co tam děláš?";

struct Running(Child, std::path::PathBuf);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn respond(mut s: TcpStream, infer: impl FnOnce(&Value) -> Value) {
    let mut r = BufReader::new(&s);
    let mut headers = Vec::new();
    for line in r.by_ref().lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        headers.push(line);
    }
    let reply = if headers[0].starts_with("POST /api/chat/completions ") {
        let size = headers
            .iter()
            .find_map(|h| h.strip_prefix("Content-Length: "))
            .unwrap();
        let mut bytes = vec![0; size.parse().unwrap()];
        r.read_exact(&mut bytes).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["provider"],
            json!({"zdr":true, "data_collection":"deny"})
        );
        json!({"choices":[{"message":infer(&body)}]})
    } else {
        assert!(headers[0].starts_with("GET "));
        json!([])
    }
    .to_string();
    write!(
        s,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.len(),
        reply
    )
    .unwrap();
}

fn webui(s: TcpStream, round: &mut usize) {
    respond(s, |body| {
        let text = body["messages"].to_string();
        for forbidden in [
            "prejoin",
            "not-shared",
            "One trip was delayed.",
            "You sent a video there.",
        ] {
            assert!(!text.contains(forbidden));
        }
        let has_tools = body["tools"].is_array();
        if !matches!(*round, 4 | 5) {
            assert!(!text.contains("east-answer") && !text.contains("west-answer"));
        }
        if *round >= 14 {
            assert!(
                !text.contains("turquoise canoe") && !text.contains("Visual details unavailable")
            );
        }
        if *round >= 19 {
            assert!(!text.contains("riverbank") && !text.contains("private-clip-note"));
        }
        let message = match *round {
            1 => {
                assert!(text.contains("our shared groups"));
                assert!(body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "read_shared_groups"));
                assert!(!text.contains("east-source") && !text.contains("west-source"));
                json!({"tool_calls":[
                    {"id":"1","function":{"name":"web_search","arguments":"{}"}},
                    {"id":"2","function":{"name":"read_shared_groups","arguments":"{\"action\":\"all\"}"}}
                ]})
            }
            0 | 6 | 15 | 19 | 21 | 24 => {
                assert!(!has_tools && text.contains("Classify just this new Signal DM"));
                let utterance = body["messages"][1]["content"].as_str().unwrap();
                let (expected, answer) = match *round {
                    0 => ("What happened in our shared groups?", "all"),
                    6 => ("ordinary follow-up", "other"),
                    15 => ("Any images in West?", "read"),
                    19 => (PEOPLE, "chat"),
                    21 => (REACTION, "chat"),
                    _ => (BEHAVIOR, "chat"),
                };
                assert_eq!(utterance, json!(expected).to_string());
                json!({"content":answer})
            }
            2 | 3 => {
                assert!(!has_tools);
                assert!(text.contains("private factual notes"));
                assert!(text.contains("our shared groups"));
                let east = *round == 2;
                assert_eq!(text.contains("east-source"), east);
                assert_eq!(text.contains("west-source"), !east);
                let input = body["messages"][1]["content"].as_str().unwrap();
                let row: Value = serde_json::from_str(input.lines().last().unwrap()).unwrap();
                assert_eq!(row["sender"] == "the asker", east);
                json!({"content": if east {"east-answer"} else {"west-answer"}})
            }
            4 | 5 => {
                // Only the final DM voice gets the findings together. Force
                // a copied note once: neither version may enter DM history.
                assert!(!has_tools && text.contains("synthetic DM voice"));
                assert!(
                    text.contains("private_findings")
                        && text.contains("east-answer")
                        && text.contains("west-answer")
                );
                assert!(!text.contains("east-source") && !text.contains("west-source"));
                json!({"content":if *round == 4 {"east-answer"} else {"One trip was delayed."}})
            }
            7 | 8 => {
                assert!(!text.contains("east-source") && !text.contains("west-source"));
                assert!(text.contains("ordinary follow-up"));
                assert!(!text.contains("What happened in our shared groups?"));
                if *round == 7 {
                    assert!(has_tools);
                    assert!(text.contains("already replied privately"));
                    json!({"content":"[Signal: MsgRef5] rejected draft"})
                } else {
                    assert!(
                        !has_tools && !text.contains("MsgRef") && !text.contains("rejected draft")
                    );
                    json!({"content":"ordinary answer"})
                }
            }
            9 => {
                assert!(!has_tools);
                assert!(text.contains("west-source") && text.contains("passive-correction"));
                assert!(text.contains("replying to") && text.contains("signal_header"));
                assert!(!text.contains("ordinary follow-up") && !text.contains("east-source"));
                json!({"content":"The crossing was postponed."})
            }
            10 => {
                assert!(text.contains("data:image/jpeg;base64,") && text.contains("riverbank"));
                assert!(!has_tools && !text.contains("west-source"));
                json!({"content":"A turquoise canoe beside the reeds."})
            }
            11 => {
                assert!(has_tools && text.contains("read_reply_graph"));
                json!({"tool_calls":[{"id":"3","function":{"name":"read_reply_graph","arguments":"{\"beginning\":true}"}}]})
            }
            12 => {
                assert!(text.contains("MsgRef3") && text.contains("sent 1 image"));
                assert!(text.contains("turquoise canoe") && !text.contains("east-source"));
                json!({"content":"[reply MsgRef3] A turquoise canoe beside the reeds."})
            }
            13 => {
                assert!(!has_tools && !text.contains("MsgRef") && !text.contains("east-source"));
                assert!(text.contains("turquoise canoe") && text.contains("which boat"));
                json!({"content":"Is this the boat you meant?"})
            }
            14 => {
                assert!(
                    has_tools
                        && text.contains("Any images in West?")
                        && !text.contains("riverbank")
                );
                json!({"tool_calls":[{"id":"4","function":{"name":"read_shared_groups","arguments":{"action":"read","group":"West"}}}]})
            }
            16 | 17 => {
                assert!(
                    !has_tools
                        && !text.contains("east-source")
                        && !text.contains("ordinary follow-up")
                );
                let input = body["messages"][1]["content"].as_str().unwrap();
                let rows: Vec<Value> = input
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect();
                let photo = rows.iter().find(|row| row["text"] == "riverbank").unwrap();
                assert_eq!(photo["images"], 1);
                assert_eq!(photo["sender"], "another participant");
                let clip = rows.iter().find(|row| row["videos"] == 1).unwrap();
                assert_eq!(clip["text"], "");
                assert_eq!(clip["sender"], "the asker");
                assert_eq!(clip["images"], 0);
                if *round == 17 {
                    assert!(text.contains("Start fresh.") && !text.contains("MsgRef999"));
                    json!({"content":"private-clip-note"})
                } else {
                    json!({"content":"MsgRef999 shows the video."})
                }
            }
            18 => {
                assert!(
                    !has_tools && text.contains("private-clip-note") && !text.contains("riverbank")
                );
                let facts: Value =
                    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
                assert_eq!(facts["verified_titles"], json!(["West"]));
                assert!(facts["recent_dm"].to_string().contains("ordinary answer"));
                assert_eq!(
                    facts["private_findings"][0]["media_in_available_posts"],
                    json!({"videos":1,"photos":1,"by_asker":{"videos":1,"photos":0}})
                );
                json!({"content":"You sent a video there."})
            }
            23 => {
                assert!(has_tools);
                // Repeat the mistaken directory proposal from the real conversation.
                json!({"tool_calls":[{"id":"5","function":{"name":"read_shared_groups","arguments":{"action":"list"}}}]})
            }
            20 | 22 | 25 => {
                assert!(!has_tools && text.contains("No new group lookup"));
                assert!(!text.contains("east-source") && !text.contains("west-source"));
                if *round == 20 {
                    assert!(text.contains(PEOPLE) && !text.contains("Any images in West?"));
                }
                if *round == 22 {
                    assert!(text.contains("You gave group names.") && text.contains(REACTION));
                    assert!(!text.contains("Any images in West?") && text.contains(PEOPLE));
                }
                json!({"content":match *round {
                    20 => "Tebe znám z tohohle chatu.",
                    22 => "Jo, to byly názvy skupin.",
                    _ => "Reaguju na zprávy, když mě někdo osloví.",
                }})
            }
            26 => {
                assert!(!has_tools && text.contains("synthetic DM voice"));
                let facts: Value =
                    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
                assert_eq!(
                    facts["private_findings"],
                    json!([{"group":"Quiet","available":false}])
                );
                json!({"content":"I can't tell whether you shared a clip there."})
            }
            _ => panic!("unexpected inference"),
        };
        *round += 1;
        message
    });
}

fn start(name: &str, web: std::net::SocketAddr) -> (Running, TcpStream) {
    let signal = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = std::env::temp_dir().join(format!("crawly-synthetic-{name}-{}", std::process::id()));
    std::fs::create_dir(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_signal-bot-crawly"));
    command.env_clear();
    if name == "review" {
        command
            .env("CRAWLY_TRACE_PATH", home.join("trace.jsonl"))
            .env("CRAWLY_TRACE_PROBES", "boat,weekends");
    }
    let bot = Running(
        command
            .env("HOME", &home)
            .env("SIGNAL_CLI_ATTACHMENTS", &home)
            .env("BOT_STATE_KEY", "synthetic-store")
            .env("OPEN_WEBUI_URL", format!("http://{web}"))
            .env("OPEN_WEBUI_API_KEY", "synthetic")
            .env("VISION_MODEL", "synthetic-vision")
            .env("DM_PROMPT", "synthetic DM voice")
            .env("BOT_UUID", ME)
            .env("SIGNAL_PHONE_NUMBER", "+15550001000")
            .env("SIGNAL_CLI_TCP", signal.local_addr().unwrap().to_string())
            .env("READ_RECEIPTS", "false")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
        home,
    );
    let (socket, _) = signal.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    (bot, socket)
}

#[test]
fn reviewing_a_copied_answer_keeps_the_historical_swipe_and_current_speaker() {
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = http.local_addr().unwrap();
    const FIRST: &str = "I would take the early boat to avoid the evening rush.";
    let provider = std::thread::spawn(move || {
        let mut round = 0;
        while round < 3 {
            respond(http.accept().unwrap().0, |body| {
                round += 1;
                let prompt = body["messages"].to_string();
                match round {
                    1 => json!({"content": FIRST}),
                    2 => {
                        let focus = body["messages"].as_array().unwrap().last().unwrap()["content"]
                            .as_str()
                            .unwrap();
                        assert!(
                            focus.contains("The speaker changed. Mira (p")
                                && focus.contains(") spoke earlier. Lee (p")
                                && focus.contains(") is speaking now."),
                            "{focus}"
                        );
                        assert!(prompt.contains("MsgRef1") && prompt.contains("which boat?"));
                        json!({"content":format!("[reply MsgRef1] @Lee, Yes. {FIRST}")})
                    }
                    _ => {
                        assert!(!body["tools"].is_array());
                        assert!(
                            prompt.contains("passage of your reply 1")
                                && prompt.contains("which boat?")
                        );
                        assert!(!prompt.contains("MsgRef") && !prompt.contains("@Lee"));
                        json!({"content":r#"{"repeat_of":1,"revision":"Do weekends include Friday evening?"}"#})
                    }
                }
            });
        }
    });
    let (bot, mut socket) = start("review", web);
    let mut sent = 0;
    for line in BufReader::new(socket.try_clone().unwrap()).lines() {
        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let mut post = |ts, who, text| {
            let env = json!({"sourceUuid":who,"sourceName":"private alias","dataMessage":{
                "groupInfo":{"groupId":"w","revision":5}, "timestamp":ts, "message":text,
                "mentions":[{"start":0,"length":1,"uuid":ME}]
            }});
            writeln!(
                socket,
                "{}",
                json!({"method":"receive","params":{"result":{"envelope":env}}})
            )
            .unwrap();
        };
        let result = match req["method"].as_str().unwrap() {
            "subscribeReceive" => {
                post(1, WHO, "\u{fffc} which boat?");
                json!(1)
            }
            "listContacts" => json!([
                {"uuid":WHO,"profile":{"givenName":"Mira"}},
                {"uuid":OTHER,"profile":{"givenName":"Lee"}}
            ]),
            "listGroups" => json!([{"id":"w","name":"West"}]),
            "send" if sent == 0 => {
                assert_eq!(req["params"]["message"], FIRST);
                sent += 1;
                post(3, OTHER, "\u{fffc} fares are lower on weekends");
                json!({"timestamp":2})
            }
            "send" => {
                let p = &req["params"];
                assert_eq!(p["quoteTimestamp"], 1);
                assert_eq!(p["quoteAuthor"], WHO);
                assert_eq!(p["mention"], json!([format!("0:1:{OTHER}")]));
                assert_eq!(
                    p["message"],
                    "\u{fffc}, Do weekends include Friday evening?"
                );
                sent += 1;
                json!({"timestamp":4})
            }
            _ => json!([]),
        };
        writeln!(socket, "{}", json!({"id":req["id"],"result":result})).unwrap();
        if sent == 2 {
            break;
        }
    }
    assert_eq!(sent, 2);
    provider.join().unwrap();
    let path = bot.1.join("trace.jsonl");
    let start = std::time::Instant::now();
    let raw = loop {
        let raw = std::fs::read_to_string(&path).unwrap();
        if raw.matches("delivery.result").count() == 2 && raw.ends_with('\n') {
            break raw;
        }
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(10));
    };
    for private in [
        "boat",
        "weekends",
        WHO,
        OTHER,
        ME,
        "private alias",
        "synthetic",
        "@Lee",
        FIRST,
    ] {
        assert!(!raw.contains(private));
    }
    let events: Vec<Value> = raw
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let mut attempts = std::collections::HashSet::new();
    for event in &events {
        if event["event"] == "inference.start" {
            let id = event["request"].as_u64().unwrap();
            assert!(attempts.insert(id));
            for stage in [
                "inference.request",
                "inference.http",
                "inference.response",
                "inference.end",
            ] {
                assert!(events
                    .iter()
                    .any(|e| e["request"] == id && e["event"] == stage));
            }
        }
    }
    assert_eq!(attempts.len(), 3);
    let turn = &events.last().unwrap()["turn"];
    assert!(turn.is_string());
    let rows: Vec<_> = events.iter().filter(|e| e["turn"] == *turn).collect();
    for stage in [
        "inbound.accepted",
        "route",
        "context.start",
        "agent.round",
        "inference.request",
        "inference.response",
        "inference.end",
        "review.revised",
        "validation.result",
        "delivery.plan",
        "delivery.result",
    ] {
        assert!(rows.iter().any(|e| e["event"] == stage), "missing {stage}");
    }
    assert!(rows
        .iter()
        .any(|e| e["event"] == "delivery.plan" && e["data"]["hits"] == json!([1])));
}

#[test]
fn mimic_uses_visible_authored_lines_and_only_the_explicitly_restored_source() {
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = http.local_addr().unwrap();
    let (tx, requests) = std::sync::mpsc::channel();
    let provider = std::thread::spawn(move || {
        let mut calls = 0;
        while calls < 3 {
            respond(http.accept().unwrap().0, |body| {
                calls += 1;
                let prompt = body["messages"].to_string();
                if calls == 1 {
                    assert_eq!(body["model"], "synthetic-vision");
                    assert!(prompt.contains("orchard caption") && prompt.contains("data:image/"));
                    return json!({"content":"silver ladder"});
                }
                tx.send(body["messages"][1]["content"].as_str().unwrap().to_string())
                    .unwrap();
                json!({"content":r#"{"description":"Gardener","personality":"Concise","examples":[{"in":"Rain?","out":"just a bit"},{"in":"Lunch?","out":"what time?"}]}"#})
            });
        }
    });
    let (_bot, mut socket) = start("mimic", web);
    let mut sent = 0;
    for line in BufReader::new(socket.try_clone().unwrap()).lines() {
        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let mut post = |ts, who, group, mut data: Value| {
            data["timestamp"] = json!(ts);
            data["groupInfo"] = json!({"groupId":group,"revision":5});
            let env = json!({"sourceUuid":who,"dataMessage":data});
            writeln!(
                socket,
                "{}",
                json!({"method":"receive","params":{"result":{"envelope":env}}})
            )
            .unwrap();
        };
        let command = |text| {
            json!({"message":format!("\u{fffc} {text}"),
            "mentions":[{"start":0,"length":1,"uuid":ME}]})
        };
        let tagged = || {
            json!({"message":"\u{fffc} mimic \u{fffc}","mentions":[
            {"start":0,"length":1,"uuid":ME},{"start":8,"length":1,"uuid":WHO}]})
        };
        let result = match req["method"].as_str().unwrap() {
            "subscribeReceive" => {
                post(1, WHO, "e", json!({"message":"east pears"}));
                post(2, OTHER, "w", json!({"message":"unrelated mulch"}));
                post(3, OTHER, "w", json!({"message":"which tree?"}));
                post(
                    4,
                    WHO,
                    "w",
                    json!({"message":"orchard caption","quote":{"id":3,"authorUuid":OTHER},
                    "attachments":[{"id":"photo","contentType":"image/jpeg","size":8}]}),
                );
                post(5, WHO, "w", json!({"message":"old plum"}));
                for ts in 6..19 {
                    post(
                        ts,
                        WHO,
                        "w",
                        json!({"message":format!("hidden apple {ts}")}),
                    );
                }
                // Finish processing the photo before asking for the first card.
                post(19, WHO, "w", command("characters"));
                json!(1)
            }
            "listGroups" => json!([{"id":"w","name":"West"},{"id":"e","name":"East"}]),
            "listContacts" => json!([
                {"uuid":WHO,"profile":{"givenName":"Mira"}},
                {"uuid":OTHER,"profile":{"givenName":"Lee"}}
            ]),
            "getAttachment" => json!({"data":"/9j/4HJlc3Q="}),
            "send" => {
                assert_eq!(req["params"]["groupId"], "w");
                let text = req["params"]["message"].as_str().unwrap();
                sent += 1;
                match sent {
                    1 => post(21, WHO, "w", command("mimic me")),
                    2 | 5 => {
                        assert!(text.starts_with("Made "), "{text}");
                        let prompt = requests.try_recv().unwrap();
                        for forbidden in [
                            "silver ladder",
                            "data:image/",
                            "east pears",
                            "unrelated mulch",
                            "restore this",
                        ] {
                            assert!(!prompt.contains(forbidden), "{forbidden}");
                        }
                        assert!(prompt.contains("Mira"));
                        let rows: Vec<Value> = prompt
                            .lines()
                            .filter_map(|line| serde_json::from_str(line).ok())
                            .filter(|r: &Value| r["wrote"].is_string())
                            .collect();
                        assert!(rows.iter().any(|r| r["wrote"] == "old plum"));
                        assert_eq!(rows.len(), 15);
                        for old in ["orchard caption", "which tree?", "hidden apple"] {
                            assert_eq!(prompt.contains(old), sent == 2, "{old}");
                        }
                        if sent == 2 {
                            assert!(rows.iter().any(|r| r["reply_to_peer"] == "which tree?"
                                && r["wrote"] == "orchard caption"));
                            post(23, WHO, "w", command("forget"));
                        } else {
                            for ts in 25..39 {
                                assert!(rows
                                    .iter()
                                    .any(|r| r["wrote"] == format!("fresh peach {ts}")));
                            }
                            post(
                                44,
                                OTHER,
                                "w",
                                json!({"remoteDelete":{"targetTimestamp":41}}),
                            );
                            post(45, OTHER, "w", command("characters"));
                        }
                    }
                    3 => {
                        assert!(text.starts_with("Fresh start."), "{text}");
                        for ts in 25..39 {
                            post(ts, WHO, "w", json!({"message":format!("fresh peach {ts}")}));
                        }
                        post(39, OTHER, "w", tagged());
                    }
                    4 => {
                        assert!(text.contains("14/15"), "{text}");
                        assert!(requests.try_recv().is_err());
                        post(
                            41,
                            OTHER,
                            "w",
                            json!({"message":"restore this","quote":{"id":5,"authorUuid":WHO,"text":"old plum"}}),
                        );
                        post(42, OTHER, "w", tagged());
                    }
                    _ => assert!(text.starts_with("No characters"), "{text}"),
                }
                json!({"timestamp":([20,22,24,40,43,46][sent-1])})
            }
            _ => json!([]),
        };
        writeln!(socket, "{}", json!({"id":req["id"],"result":result})).unwrap();
        if sent == 6 {
            break;
        }
    }
    assert_eq!(sent, 6);
    provider.join().unwrap();
}

#[test]
fn each_dm_mimic_sees_only_its_prefix_and_its_own_swipe_can_restore_one_line() {
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = http.local_addr().unwrap();
    let provider = std::thread::spawn(move || loop {
        let mut answered = false;
        respond(http.accept().unwrap().0, |body| {
            answered = true;
            let prompt = body["messages"][1]["content"].as_str().unwrap();
            assert!(prompt.contains("old violet"));
            assert!(!prompt.contains("old rose") && !prompt.contains("mimic me"));
            assert_eq!(prompt.matches("\"wrote\":").count(), 15);
            assert!(!body["tools"].is_array());
            json!({"content":r#"{"personality":"Brief","examples":[{"in":"Lunch?","out":"later"},{"in":"Did you see it?","out":"see what?"}]}"#})
        });
        if answered {
            break;
        }
    });
    let (_bot, mut socket) = start("dm-mimic", web);
    let mut replies = Vec::new();
    for line in BufReader::new(socket.try_clone().unwrap()).lines() {
        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let result = match req["method"].as_str().unwrap() {
            "subscribeReceive" => {
                for ts in 1..=20 {
                    let text = match ts {
                        1 => "old violet".to_string(),
                        2 => "old rose".to_string(),
                        3 => "forget".to_string(),
                        17 | 19 | 20 => "mimic me".to_string(),
                        _ => format!("new flower {ts}"),
                    };
                    let mut dm = json!({"message":text, "timestamp":ts, "expiresInSeconds":0});
                    if ts == 20 {
                        dm["quote"] = json!({"id":1,"authorUuid":WHO,"text":"old rose"});
                    }
                    let env = json!({"sourceUuid":WHO,"dataMessage":dm});
                    writeln!(
                        socket,
                        "{}",
                        json!({"method":"receive","params":{"result":{"envelope":env}}})
                    )
                    .unwrap();
                }
                json!(1)
            }
            "listGroups" => json!([{"id":"w","name":"West"}]),
            "listContacts" => json!([{"uuid":WHO,"profile":{"givenName":"Mira"}}]),
            "send" => {
                replies.push(req["params"]["message"].as_str().unwrap().to_string());
                json!({"timestamp":20+replies.len()})
            }
            _ => json!([]),
        };
        writeln!(socket, "{}", json!({"id":req["id"],"result":result})).unwrap();
        if replies.len() == 4 {
            break;
        }
    }
    for (reply, expected) in replies
        .iter()
        .zip(["Fresh start.", "13/15", "14/15", "Made "])
    {
        assert!(reply.starts_with(expected), "{reply}");
    }
    assert_eq!(replies.len(), 4);
    provider.join().unwrap();
}

#[test]
fn a_swipe_is_conversation_and_forget_during_inference_wins_over_the_draft() {
    fn event(mut wire: &TcpStream, mut data: Value) {
        data["groupInfo"] = json!({"groupId":"w","revision":5});
        data["expiresInSeconds"] = json!(0);
        let env = json!({"sourceUuid":WHO,"dataMessage":data});
        writeln!(
            wire,
            "{}",
            json!({"method":"receive","params":{"result":{"envelope":env}}})
        )
        .unwrap();
    }
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = http.local_addr().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let provider = std::thread::spawn(move || {
        let mut round = 0;
        while round < 3 {
            respond(http.accept().unwrap().0, |body| {
                let prompt = body["messages"].to_string();
                round += 1;
                if round == 1 {
                    let wire = receive.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert!(prompt.contains("Persona off?") && prompt.contains("old-motif"));
                    // A second queued reset must still fence media between
                    // the two. Only the photo after both may reach vision.
                    for ts in [4, 6] {
                        event(
                            &wire,
                            json!({"timestamp":ts,"message":"\u{fffc} forget",
                            "mentions":[{"start":0,"length":1,"uuid":ME}]}),
                        );
                        let photo = if ts == 4 { "old-motif" } else { "photo" };
                        event(
                            &wire,
                            json!({"timestamp":ts+1,"message":photo,
                            "attachments":[{"id":photo,"contentType":"image/jpeg","size":8}]}),
                        );
                    }
                    event(
                        &wire,
                        json!({"timestamp":8,"message":"\u{fffc}",
                        "mentions":[{"start":0,"length":1,"uuid":ME}],"quote":{"id":7,"authorUuid":WHO}}),
                    );
                    return json!({"content":"old-unsent-draft"});
                }
                for stale in [
                    "old-motif",
                    "old-unsent-draft",
                    "Persona off",
                    "plain Crawly again",
                ] {
                    assert!(
                        !prompt.contains(stale),
                        "pre-reset evidence leaked into round {round}"
                    );
                }
                if round == 2 {
                    assert_eq!(body["model"], "synthetic-vision");
                    json!({"content":"silver kite"})
                } else {
                    assert!(prompt.contains("silver kite") && prompt.contains("bare tag"));
                    json!({"content":"Beautiful kite!"})
                }
            });
        }
    });
    let (_bot, mut socket) = start("reset", web);
    send.send(socket.try_clone().unwrap()).unwrap();
    let mut sent = 0;
    for line in BufReader::new(socket.try_clone().unwrap()).lines() {
        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let result = match req["method"].as_str().unwrap() {
            "subscribeReceive" => {
                event(
                    &socket,
                    json!({"timestamp":1,"message":"\u{fffc} persona 0",
                    "mentions":[{"start":0,"length":1,"uuid":ME}]}),
                );
                json!(1)
            }
            "listGroups" => json!([{"id":"w","name":"West"}]),
            "getAttachment" => json!({"data":"/9j/4HJlc3Q="}),
            "send" => {
                let p = &req["params"];
                assert_eq!(p["groupId"], "w");
                let text = p["message"].as_str().unwrap();
                sent += 1;
                match sent {
                    1 => {
                        assert!(text.starts_with("Persona off."));
                        event(
                            &socket,
                            json!({"timestamp":3,"message":"Persona off? What about the old-motif?",
                            "quote":{"id":2,"authorUuid":ME}}),
                        );
                        json!({"timestamp":2})
                    }
                    2 => {
                        assert!(text.starts_with("Fresh start."));
                        json!({"timestamp":9})
                    }
                    _ => {
                        assert_eq!(text, "Beautiful kite!");
                        assert_eq!(p["quoteTimestamp"], 8);
                        json!({"timestamp":10})
                    }
                }
            }
            _ => json!([]),
        };
        writeln!(socket, "{}", json!({"id":req["id"],"result":result})).unwrap();
        if sent == 3 {
            break;
        }
    }
    assert_eq!(sent, 3);
    provider.join().unwrap();
}

#[test]
fn shared_read_is_terminal_isolated_and_not_replayed_on_followup() {
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = http.local_addr().unwrap();
    let provider = std::thread::spawn(move || {
        let mut round = 0;
        while round < 27 {
            webui(http.accept().unwrap().0, &mut round);
        }
    });
    let (_bot, mut socket) = start("shared", web);
    let mut sent = 0;
    for line in BufReader::new(socket.try_clone().unwrap()).lines() {
        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let params = &req["params"];
        let mut event = |ts, who, text, group: Value| {
            let env = json!({"sourceUuid":who,"dataMessage":{"timestamp":ts,"message":text,"groupInfo":group}});
            writeln!(
                socket,
                "{}",
                json!({"method":"receive","params":{"result":{"envelope":env}}})
            )
            .unwrap();
        };
        let result = match req["method"].as_str().unwrap() {
            "subscribeReceive" => {
                event(1, WHO, "prejoin", json!({"groupId":"e","revision":2}));
                event(2, WHO, "east-source", json!({"groupId":"e","revision":4}));
                event(3, OTHER, "west-source", json!({"groupId":"w","revision":5}));
                event(4, OTHER, "not-shared", json!({"groupId":"n","revision":5}));
                event(5, WHO, "groups", Value::Null);
                event(6, WHO, "What happened in our shared groups?", Value::Null);
                json!(1)
            }
            "listGroups" if params["memberUuid"].is_null() => {
                if sent == 10 {
                    json!([{"id":"q","name":"Quiet"}])
                } else {
                    json!([{"id":"e","name":"East"},{"id":"w","name":"West"},{"id":"n","name":"Hidden"}])
                }
            }
            "listGroups" => {
                assert!(
                    !matches!(sent, 6 | 8 | 9),
                    "an ordinary DM must not start discovery"
                );
                assert_eq!(params["memberUuid"], WHO);
                if params["groupId"][0] == "n" {
                    json!({})
                } else {
                    json!({"botJoined":3,"memberJoined":4,"revision":5})
                }
            }
            "getAttachment" => json!({"data":"/9j/4HJlc3Q="}),
            "send" if sent == 4 => {
                assert_eq!(params["groupId"], "w");
                assert_eq!(params["quoteAuthor"], OTHER);
                assert_eq!(params["quoteTimestamp"], 17);
                assert_eq!(params["quoteMessage"], "riverbank");
                assert_eq!(params["message"], "Is this the boat you meant?");
                sent += 1;
                // Captionless video, stay off, no usable preview. A DM
                // about photos should still learn that it was a video.
                let media = json!({"timestamp":518400019,"attachments":[{"id":"clip","contentType":"video/mp4","size":30000000}],
                    "groupInfo":{"groupId":"w","revision":5}});
                writeln!(socket,"{}",json!({"method":"receive","params":{"result":{"envelope":{"sourceUuid":WHO,"dataMessage":media}}}})).unwrap();
                let dm = json!({"timestamp":518400020,"message":"Any images in West?"});
                writeln!(socket,"{}",json!({"method":"receive","params":{"result":{"envelope":{"sourceUuid":WHO,"dataMessage":dm}}}})).unwrap();
                json!({"timestamp":518400018})
            }
            "send" if sent == 3 => {
                assert_eq!(params["groupId"], "w");
                assert!(params["message"]
                    .as_str()
                    .unwrap()
                    .contains("The crossing was postponed."));
                assert!(params["message"]
                    .as_str()
                    .unwrap()
                    .contains("2 messages summarized"));
                sent += 1;
                // A passive image, older than the entire PickRef window.
                let mut photo = json!({"timestamp":17,"message":"riverbank","attachments":[{"id":"photo","contentType":"image/jpeg","size":8}]});
                photo["groupInfo"] = json!({"groupId":"w","revision":5});
                writeln!(socket,"{}",json!({"method":"receive","params":{"result":{"envelope":{"sourceUuid":OTHER,"dataMessage":photo}}}})).unwrap();
                for ts in 18..40 {
                    let dm = json!({"timestamp":ts,"message":"background","groupInfo":{"groupId":"w","revision":5}});
                    writeln!(socket,"{}",json!({"method":"receive","params":{"result":{"envelope":{"sourceUuid":WHO,"dataMessage":dm}}}})).unwrap();
                }
                let dm = json!({"timestamp":518400017,"message":"\u{fffc} which boat was it?","groupInfo":{"groupId":"w","revision":5},"mentions":[{"start":0,"length":1,"uuid":"00000000-0000-4000-8000-000000000103"}]});
                writeln!(socket,"{}",json!({"method":"receive","params":{"result":{"envelope":{"sourceUuid":WHO,"dataMessage":dm}}}})).unwrap();
                json!({"timestamp":16})
            }
            "send" => {
                assert_eq!(params["recipient"], json!([WHO]));
                let expected = [
                    "• East\n• West",
                    "One trip was delayed.",
                    "ordinary answer",
                    "",
                    "",
                    "You sent a video there.",
                    "Tebe znám z tohohle chatu.",
                    "• East\n• West",
                    "Jo, to byly názvy skupin.",
                    "Reaguju na zprávy, když mě někdo osloví.",
                    "I can't tell whether you shared a clip there.",
                ];
                assert_eq!(params["message"], expected[sent]);
                sent += 1;
                if sent == 2 {
                    event(7, WHO, "ordinary follow-up", Value::Null);
                }
                if (6..=10).contains(&sent) {
                    event(
                        518400020 + sent,
                        WHO,
                        [
                            PEOPLE,
                            "groups",
                            REACTION,
                            BEHAVIOR,
                            "group Quiet | Did I send a video?",
                        ][sent - 6],
                        Value::Null,
                    );
                }
                if sent == 3 {
                    // Stay was never enabled. One earlier and one same-batch
                    // passive message should reach only this group's digest.
                    for dm in [
                        json!({"timestamp":14,"message":"passive-correction","quote":{"id":3,"authorUuid":OTHER}}),
                        json!({"timestamp":15,"message":"\u{fffc} summarize","mentions":[{"start":0,"length":1,"uuid":"00000000-0000-4000-8000-000000000103"}]}),
                    ] {
                        let mut env = json!({"sourceUuid":WHO,"dataMessage":dm});
                        env["dataMessage"]["groupInfo"] = json!({"groupId":"w","revision":5});
                        writeln!(
                            socket,
                            "{}",
                            json!({"method":"receive","params":{"result":{"envelope":env}}})
                        )
                        .unwrap();
                    }
                }
                json!({"timestamp":10+sent})
            }
            _ => json!([]),
        };
        writeln!(socket, "{}", json!({"id":req["id"],"result":result})).unwrap();
        if sent == 11 {
            break;
        }
    }
    assert_eq!(sent, 11);
    provider.join().unwrap();
}
