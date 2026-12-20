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

struct Running(Child, std::path::PathBuf);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn webui(mut s: TcpStream, round: &mut usize) {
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
        let size = headers.iter().find_map(|h| h.strip_prefix("Content-Length: ")).unwrap();
        let mut bytes = vec![0; size.parse().unwrap()];
        r.read_exact(&mut bytes).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["provider"], json!({"zdr":true, "data_collection":"deny"}));
        let text = body["messages"].to_string();
        for forbidden in ["prejoin", "not-shared", "west-answer", "east-answer"] {
            assert!(!text.contains(forbidden));
        }
        let has_tools = body["tools"].is_array();
        let message = match *round {
            0 => {
                assert!(text.contains("our shared groups"));
                assert!(body["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == "read_shared_groups"));
                assert!(!text.contains("east-source") && !text.contains("west-source"));
                json!({"tool_calls":[
                    {"id":"1","function":{"name":"web_search","arguments":"{}"}},
                    {"id":"2","function":{"name":"read_shared_groups","arguments":"{\"action\":\"all\"}"}}
                ]})
            }
            1 | 2 => {
                assert!(!has_tools);
                assert!(text.contains("our shared groups"));
                let east = *round == 1;
                assert_eq!(text.contains("east-source"), east);
                assert_eq!(text.contains("west-source"), !east);
                let input = body["messages"][1]["content"].as_str().unwrap();
                let row: Value = serde_json::from_str(input.lines().last().unwrap()).unwrap();
                assert_eq!(row["dm_requester"], east);
                json!({"content": if east {"east-answer"} else {"west-answer"}})
            }
            3 | 4 => {
                assert!(!text.contains("east-source") && !text.contains("west-source"));
                assert!(text.contains("ordinary follow-up"));
                if *round == 3 {
                    assert!(has_tools);
                    json!({"content":"[Signal: MsgRef5] rejected draft"})
                } else {
                    assert!(!has_tools && !text.contains("MsgRef") && !text.contains("rejected draft"));
                    json!({"content":"ordinary answer"})
                }
            }
            5 => {
                assert!(!has_tools);
                assert!(text.contains("west-source") && text.contains("passive-correction"));
                assert!(text.contains("replying to") && text.contains("signal_header"));
                assert!(!text.contains("ordinary follow-up") && !text.contains("east-source"));
                json!({"content":"The crossing was postponed."})
            }
            6 => {
                assert!(text.contains("data:image/jpeg;base64,") && text.contains("riverbank"));
                assert!(!has_tools && !text.contains("west-source"));
                json!({"content":"A turquoise canoe beside the reeds."})
            }
            7 => {
                assert!(has_tools && text.contains("read_reply_graph"));
                json!({"tool_calls":[{"id":"3","function":{"name":"read_reply_graph","arguments":"{\"beginning\":true}"}}]})
            }
            8 => {
                assert!(text.contains("MsgRef3") && text.contains("sent 1 image"));
                assert!(text.contains("turquoise canoe") && !text.contains("east-source"));
                json!({"content":"[reply MsgRef3] A turquoise canoe beside the reeds."})
            }
            9 => {
                assert!(!has_tools && !text.contains("MsgRef") && !text.contains("east-source"));
                assert!(text.contains("turquoise canoe") && text.contains("which boat"));
                json!({"content":"Is this the boat you meant?"})
            }
            _ => panic!("unexpected inference"),
        };
        *round += 1;
        json!({"choices":[{"message": message}]})
    } else {
        assert!(headers[0].starts_with("GET "));
        json!([])
    }.to_string();
    write!(
        s,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.len(),
        reply
    )
    .unwrap();
}

#[test]
fn shared_read_is_terminal_isolated_and_not_replayed_on_followup() {
    let signal = TcpListener::bind("127.0.0.1:0").unwrap();
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = http.local_addr().unwrap();
    let provider = std::thread::spawn(move || {
        let mut round = 0;
        while round < 10 {
            webui(http.accept().unwrap().0, &mut round);
        }
    });
    let home = std::env::temp_dir().join(format!("crawly-synthetic-{}", std::process::id()));
    std::fs::create_dir(&home).unwrap();
    let _bot = Running(
        Command::new(env!("CARGO_BIN_EXE_signal-bot-crawly"))
            .env_clear()
            .env("HOME", &home)
            .env("SIGNAL_CLI_ATTACHMENTS", &home)
            .env("BOT_STATE_KEY", "synthetic-store")
            .env("OPEN_WEBUI_URL", format!("http://{web}"))
            .env("OPEN_WEBUI_API_KEY", "synthetic")
            .env("VISION_MODEL", "synthetic-vision")
            .env("BOT_UUID", "00000000-0000-4000-8000-000000000103")
            .env("SIGNAL_PHONE_NUMBER", "+15550001000")
            .env("SIGNAL_CLI_TCP", signal.local_addr().unwrap().to_string())
            .env("READ_RECEIPTS", "false")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
        home,
    );
    let (mut socket, _) = signal.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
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
                json!([{"id":"e","name":"East"},{"id":"w","name":"West"},{"id":"n","name":"Hidden"}])
            }
            "listGroups" => {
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
                    "East:\neast-answer\n\nWest:\nwest-answer",
                    "ordinary answer",
                ];
                assert_eq!(params["message"], expected[sent]);
                sent += 1;
                if sent == 2 {
                    event(7, WHO, "ordinary follow-up", Value::Null);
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
        if sent == 5 {
            break;
        }
    }
    assert_eq!(sent, 5);
    provider.join().unwrap();
}
