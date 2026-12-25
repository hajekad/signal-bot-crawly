//! One isolated home, fake Signal daemon and scripted model per test.
use base64::prelude::*;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub const BOT: &str = "00000000-0000-4000-8000-000000000103";
pub const MIRA: &str = "00000000-0000-4000-8000-000000000101";
pub const LEE: &str = "00000000-0000-4000-8000-000000000102";
const WAIT: Duration = Duration::from_secs(15);
const DEFAULT: &[u8] = include_bytes!("../fixtures/characters/keeper.json");

#[derive(Default)]
struct Script {
    replies: VecDeque<String>,
    calls: Vec<Value>,
}

pub struct Chat {
    home: PathBuf,
    child: Option<Child>,
    wire: Option<BufReader<TcpStream>>,
    server: Option<thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    url: String,
    script: Arc<Mutex<Script>>,
    pub time: u64,
    pub room: &'static str,
    pub attachment: Vec<u8>,
}

impl Drop for Chat {
    fn drop(&mut self) {
        self.shutdown();
        self.stop.store(true, Ordering::Release);
        let result = self.server.take().unwrap().join();
        let _ = fs::remove_dir_all(&self.home);
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

impl Chat {
    pub fn new() -> Self {
        static SERIAL: AtomicUsize = AtomicUsize::new(0);
        let home = std::env::temp_dir().join(format!(
            "crawly-character-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&home).unwrap();
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", http.local_addr().unwrap());
        http.set_nonblocking(true).unwrap();
        let script = Arc::new(Mutex::new(Script::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (model, done) = (script.clone(), stop.clone());
        let server = thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                let socket = match http.accept() {
                    Ok((socket, _)) => socket,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("fixture HTTP accept: {e}"),
                };
                socket.set_read_timeout(Some(WAIT)).unwrap();
                super::web::respond(socket, |body| {
                    // Voice selection may race the next turn. It is not a chat completion.
                    if body["messages"][0]["content"]
                        .as_str()
                        .is_some_and(|s| s.contains("Pick the voice that best fits this character"))
                    {
                        return json!({"content":"Alice"});
                    }
                    let mut state = model.lock().unwrap();
                    state.calls.push(body.clone());
                    json!({"content":state.replies.pop_front().unwrap_or_else(||"Unexpected completion".into())})
                });
            }
        });
        let mut chat = Self {
            home,
            child: None,
            wire: None,
            server: Some(server),
            stop,
            url,
            script,
            time: 0,
            room: "west",
            attachment: vec![],
        };
        fs::write(chat.home.join("fixture.json"), DEFAULT).unwrap();
        chat.restart();
        chat
    }

    fn shutdown(&mut self) {
        if let Some(mut bot) = self.child.take() {
            let _ = bot.kill();
            let _ = bot.wait();
        }
        self.wire = None;
    }

    pub fn restart(&mut self) {
        self.shutdown();
        let signal = TcpListener::bind("127.0.0.1:0").unwrap();
        signal.set_nonblocking(true).unwrap();
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_signal-bot-crawly"))
                .env_clear()
                .current_dir(&self.home)
                .env("HOME", &self.home)
                .env("SIGNAL_CLI_ATTACHMENTS", &self.home)
                .env("BOT_STATE_KEY", "synthetic-test")
                .env("OPEN_WEBUI_API_KEY", "synthetic")
                .env("OPEN_WEBUI_URL", &self.url)
                .env("BOT_UUID", BOT)
                .env("BOT_NAME", "Station")
                .env("SIGNAL_PHONE_NUMBER", "+15550001000")
                .env("SIGNAL_CLI_TCP", signal.local_addr().unwrap().to_string())
                .env("CRAWLY_DEFAULT_CARD", self.home.join("fixture.json"))
                .env("CRAWLY_COMPACT_PROMPT", "1")
                .env("READ_RECEIPTS", "false")
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let start = Instant::now();
        let socket = loop {
            if let Ok((socket, _)) = signal.accept() {
                break socket;
            }
            assert!(
                start.elapsed() < WAIT
                    && self.child.as_mut().unwrap().try_wait().unwrap().is_none(),
                "bot did not connect"
            );
            thread::sleep(Duration::from_millis(5));
        };
        socket.set_read_timeout(Some(WAIT)).unwrap();
        self.wire = Some(BufReader::new(socket));
        self.until("subscribeReceive");
    }

    fn write(&mut self, v: Value) {
        writeln!(self.wire.as_mut().unwrap().get_mut(), "{v}").unwrap();
    }

    fn until(&mut self, expected: &str) -> Value {
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < WAIT, "waiting for {expected}");
            let mut line = String::new();
            assert!(
                self.wire.as_mut().unwrap().read_line(&mut line).unwrap() > 0,
                "bot stopped before {expected}"
            );
            let req: Value = serde_json::from_str(&line).unwrap();
            let method = req["method"].as_str().unwrap();
            let result = match method {
                "subscribeReceive" => json!(1),
                "listContacts" => {
                    json!([{"uuid":MIRA,"profile":{"givenName":"Mira"}},{"uuid":LEE,"profile":{"givenName":"Lee"}}])
                }
                "listGroups" => json!([{"id":"west","name":"West"},{"id":"east","name":"East"}]),
                "getAttachment" => json!({"data":BASE64_STANDARD.encode(&self.attachment)}),
                "send" => {
                    assert_eq!(expected, "send");
                    assert_eq!(req["params"]["groupId"], self.room);
                    self.time += 1;
                    json!({"timestamp":self.time})
                }
                "sendReaction" => panic!("unexpected reaction instead of a written answer"),
                _ => json!([]),
            };
            self.write(json!({"id":req["id"],"result":result}));
            if method == expected {
                return req["params"].clone();
            }
        }
    }

    pub fn post(&mut self, who: &str, mut dm: Value) -> u64 {
        self.time += 1;
        dm["timestamp"] = json!(self.time);
        dm["groupInfo"] = json!({"groupId":self.room,"revision":5});
        self.write(json!({"method":"receive","params":{"result":{"envelope":{"sourceUuid":who,"dataMessage":dm}}}}));
        self.time
    }

    pub fn turn(&mut self, mut dm: Value, answers: &[&str]) -> (Value, Vec<Value>) {
        self.script.lock().unwrap().replies = answers.iter().map(|s| s.to_string()).collect();
        let text = dm["message"].as_str().unwrap_or_default();
        dm["message"] = json!(format!("\u{fffc} {text}"));
        let mut tags = vec![json!({"start":0,"length":1,"uuid":BOT})];
        if let Some(extra) = dm["mentions"].as_array() {
            tags.extend_from_slice(extra);
        }
        dm["mentions"] = json!(tags);
        self.post(LEE, dm);
        let sent = self.until("send");
        let calls = std::mem::take(&mut self.script.lock().unwrap().calls);
        assert_eq!(
            calls.len(),
            answers.len(),
            "unexpected number of model calls; sent: {}",
            sent["message"]
        );
        (sent, calls)
    }

    pub fn command(&mut self, text: &str) -> String {
        self.turn(json!({"message":text}), &[]).0["message"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}
