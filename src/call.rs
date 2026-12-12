//! Signal calls. Crawly answers 1:1 calls from people allowed to DM it: it listens (speech
//! recognition), answers in the chat's persona or as itself (speech synthesis), sees their
//! camera, and shows pictures on its own. Slow tools run in the background, so it keeps
//! talking while they work, and what they make is also sent to the chat.
//!
//! signal-cli runs one `signal-call-tunnel` per call, which exchanges 48 kHz mono PCM over a
//! Unix socket (`unix:<path>` in the call events) and video over `<path>.video` (see the
//! tunnel's `video.rs`). Everything stays in memory; the call's transcript goes into the DM
//! conversation afterwards, like the rest of it.

use crate::memory::ChatMessage;
use crate::{agent, audio, cards, rpc, signal, store, tavern, voice};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// 10 ms of call audio, in bytes (48 kHz, 16-bit mono).
const WINDOW: usize = 960;
/// Speech starts after this many loud windows in a row...
const START_WINDOWS: usize = 3;
/// ...and ends after this much quiet.
const END_SILENCE: usize = 70;
/// Audio kept from just before speech started.
const PRE_ROLL: usize = 30;
/// Shorter bursts are noise, not speech.
const MIN_SPEECH: usize = 20;
/// One utterance is cut off here (30 s).
const MAX_SPEECH: usize = 3000;
/// They talk over Crawly for this long: it stops talking.
const BARGE_IN: usize = 30;
/// Background tasks at once per call.
const MAX_JOBS: usize = 4;
/// Crawly's camera picture.
const CAMERA_SIDE: u32 = 960;
/// Camera frames this different (mean of 0-255 on a small grayscale copy) are a change.
const CAMERA_CHANGE: u32 = 14;
const CAMERA_MIN_GAP: Duration = Duration::from_secs(3);

pub struct Settings {
    pub endpoint: rpc::Endpoint,
    pub dm_allow: Vec<String>,
    pub model: String,
    pub bot_name: String,
    pub dm_prompt: String,
    pub store_path: String,
    pub cards_dir: String,
    pub state_key: String,
}

/// Each DM's conversation as the main loop last left it: (their name, messages).
type Histories = HashMap<String, (String, Vec<ChatMessage>)>;
static HISTORIES: Mutex<Option<Histories>> = Mutex::new(None);
/// Calls that ended, as (chat, transcript), for the main loop to add to the conversation.
static FINISHED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The main loop's latest copy of a DM conversation, so a call can pick it up.
pub fn note_history(chat: &str, name: &str, messages: &[ChatMessage]) {
    let mut h = HISTORIES.lock().unwrap_or_else(|e| e.into_inner());
    h.get_or_insert_with(HashMap::new)
        .insert(chat.to_string(), (name.to_string(), messages.to_vec()));
}

fn history(chat: &str) -> (String, Vec<ChatMessage>) {
    let h = HISTORIES.lock().unwrap_or_else(|e| e.into_inner());
    h.as_ref()
        .and_then(|m| m.get(chat).cloned())
        .unwrap_or_default()
}

/// Transcripts of calls that ended since the last look, as (chat, transcript).
pub fn take_finished() -> Vec<(String, String)> {
    std::mem::take(&mut *FINISHED.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Answer calls from now on (a thread with its own connection to signal-cli).
pub fn start(settings: Settings) {
    let settings = Arc::new(settings);
    thread::spawn(move || loop {
        if let Err(e) = serve(&settings) {
            eprintln!("Calls: {}", e);
        }
        thread::sleep(Duration::from_secs(10));
    });
}

struct Ringing {
    id: i64,
    chat: String,
    socket: Option<String>,
    call: Option<Arc<Call>>,
    accepted: Instant,
}

fn serve(s: &Arc<Settings>) -> Result<(), String> {
    let mut rpc = rpc::Rpc::connect(&s.endpoint, Duration::from_millis(500))?;
    rpc.call("subscribeCallEvents", Value::Null)?;
    println!("Answering calls");
    let mut current: Option<Ringing> = None;
    loop {
        let n = match rpc.next_event()? {
            rpc::Event::Notification(n) => n,
            rpc::Event::Idle => {
                // Over, or accepted but never connected
                if current.as_ref().is_some_and(|c| match &c.call {
                    Some(call) => call.stopped(),
                    None => c.accepted.elapsed() > Duration::from_secs(90),
                }) {
                    current = None;
                }
                continue;
            }
        };
        if n["method"] != "callEvent" {
            continue;
        }
        let ev = &n["params"]["result"];
        let Some(id) = ev["callId"].as_i64() else {
            continue;
        };
        let socket = ev["inputDeviceName"]
            .as_str()
            .and_then(|d| d.strip_prefix("unix:"))
            .map(str::to_string);
        match ev["state"].as_str().unwrap_or("") {
            "RINGING_INCOMING" => {
                let chat = ev["number"]
                    .as_str()
                    .or(ev["uuid"].as_str())
                    .unwrap_or("")
                    .to_string();
                let allowed = !chat.is_empty()
                    && s.dm_allow.iter().any(|a| {
                        a == "*"
                            || a.eq_ignore_ascii_case(&chat)
                            || ev["uuid"]
                                .as_str()
                                .is_some_and(|u| a.eq_ignore_ascii_case(u))
                    });
                if current.is_some() || !allowed {
                    if !allowed {
                        eprintln!("Declined a call from someone not in DM_ALLOW");
                    }
                    let _ = rpc.call("rejectCall", json!({ "callId": id }));
                    continue;
                }
                match rpc.call("acceptCall", json!({ "callId": id })) {
                    Ok(res) => {
                        println!("Call accepted");
                        let socket = res["inputDeviceName"]
                            .as_str()
                            .and_then(|d| d.strip_prefix("unix:"))
                            .map(str::to_string)
                            .or(socket);
                        current = Some(Ringing {
                            id,
                            chat,
                            socket,
                            call: None,
                            accepted: Instant::now(),
                        });
                    }
                    Err(e) => eprintln!("Accepting a call failed: {}", e),
                }
            }
            "CONNECTED" => {
                let Some(c) = current.as_mut().filter(|c| c.id == id) else {
                    continue;
                };
                if c.call.is_some() {
                    continue;
                }
                let Some(path) = c.socket.clone().or(socket) else {
                    eprintln!(
                        "Call connected without an audio socket (is the tunnel in pipe mode?)"
                    );
                    let _ = rpc.call("hangupCall", json!({ "callId": id }));
                    continue;
                };
                println!("Call connected");
                c.call = Some(Call::begin(s.clone(), id, &c.chat, &path));
            }
            "ENDED" => {
                if let Some(c) = current.take() {
                    if c.id != id {
                        current = Some(c);
                        continue;
                    }
                    if let Some(call) = c.call {
                        call.stop();
                    }
                    println!("Call ended");
                }
            }
            _ => {}
        }
    }
}

/// What the call's conversation thread works through, in order.
enum Input {
    /// Something they said (call audio)
    Speech(Vec<u8>),
    /// A note for the model; `respond` makes it answer, `then_play` is audio for afterwards
    Note {
        text: String,
        respond: bool,
        then_play: Option<Vec<u8>>,
    },
}

/// Audio waiting to go into the call.
#[derive(Default)]
struct Speaker {
    queue: Mutex<VecDeque<u8>>,
    /// They talked over it: drop what's queued and stop producing more
    cut: AtomicBool,
}

impl Speaker {
    fn push(&self, pcm: &[u8]) -> bool {
        if self.cut.load(Ordering::SeqCst) {
            return false;
        }
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(pcm.iter().copied());
        true
    }

    fn window(&self) -> Option<[u8; WINDOW]> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.is_empty() {
            return None;
        }
        let mut w = [0u8; WINDOW];
        for b in w.iter_mut() {
            *b = q.pop_front().unwrap_or(0);
        }
        Some(w)
    }

    fn busy(&self) -> bool {
        !self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn interrupt(&self) {
        self.cut.store(true, Ordering::SeqCst);
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

struct Call {
    settings: Arc<Settings>,
    id: i64,
    chat: String,
    stopped: AtomicBool,
    inbox: Mutex<VecDeque<Input>>,
    wake: Condvar,
    speaker: Speaker,
    /// They are speaking right now
    hearing: AtomicBool,
    /// Writer for the tunnel's video socket
    video: Mutex<Option<UnixStream>>,
    jobs: AtomicUsize,
    /// The voice Crawly speaks in (the chat's, or the persona's)
    voice: Mutex<&'static voice::Voice>,
    song_running: AtomicBool,
    hang_up: AtomicBool,
    /// The call so far, for the conversation afterwards
    transcript: Mutex<Vec<String>>,
}

impl Call {
    fn begin(settings: Arc<Settings>, id: i64, chat: &str, socket: &str) -> Arc<Call> {
        let call = Arc::new(Call {
            settings,
            id,
            chat: chat.to_string(),
            stopped: AtomicBool::new(false),
            inbox: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            speaker: Speaker::default(),
            voice: Mutex::new(voice::default_voice()),
            hearing: AtomicBool::new(false),
            video: Mutex::new(None),
            jobs: AtomicUsize::new(0),
            song_running: AtomicBool::new(false),
            hang_up: AtomicBool::new(false),
            transcript: Mutex::new(Vec::new()),
        });
        let audio_path = socket.to_string();
        let c = call.clone();
        thread::spawn(move || c.run_audio(&audio_path));
        let video_path = format!("{}.video", socket);
        let c = call.clone();
        thread::spawn(move || c.run_video(&video_path));
        let c = call.clone();
        thread::spawn(move || c.converse());
        call
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.wake.notify_all();
    }

    fn post(&self, input: Input) {
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(input);
        self.wake.notify_all();
    }

    fn note(&self, text: String, respond: bool) {
        self.post(Input::Note {
            text,
            respond,
            then_play: None,
        });
    }

    /// Audio both ways, one 10 ms window per tick: their speech is cut into utterances,
    /// Crawly's queued speech goes out at the pace the tunnel plays it.
    fn run_audio(self: Arc<Self>, path: &str) {
        let Some(mut stream) = connect(path, &self) else {
            eprintln!("Call audio socket unreachable");
            return;
        };
        let _ = stream.set_nonblocking(true);
        let tick = Duration::from_millis(10);
        let mut next = Instant::now();
        let mut inbuf: Vec<u8> = Vec::new();
        let mut vad = Vad::default();
        let mut chunk = [0u8; 8192];
        let mut was_speaking = false;
        while !self.stopped() {
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        self.stop();
                        return;
                    }
                    Ok(n) => inbuf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        self.stop();
                        return;
                    }
                }
            }
            while inbuf.len() >= WINDOW {
                let window: Vec<u8> = inbuf.drain(..WINDOW).collect();
                match vad.push(&window) {
                    Heard::Utterance(pcm) => self.post(Input::Speech(pcm)),
                    Heard::Talking(windows) if windows >= BARGE_IN && self.speaker.busy() => {
                        self.speaker.interrupt();
                    }
                    _ => {}
                }
                self.hearing.store(vad.speaking(), Ordering::SeqCst);
            }
            // A few windows of lead when speech starts, so jitter doesn't cause gaps
            let speaking = self.speaker.busy();
            let windows = if speaking && !was_speaking { 3 } else { 1 };
            was_speaking = speaking;
            for _ in 0..windows {
                if let Some(w) = self.speaker.window() {
                    if write_all(&mut stream, &w).is_err() {
                        self.stop();
                        return;
                    }
                }
            }
            next += tick;
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            } else {
                next = now;
            }
        }
    }

    /// Their camera: when the picture changes enough, the vision model describes it in the
    /// background and the description joins the conversation.
    fn run_video(self: Arc<Self>, path: &str) {
        let Some(stream) = connect(path, &self) else {
            return;
        };
        if let Ok(w) = stream.try_clone() {
            *self.video.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
        }
        let mut reader = std::io::BufReader::new(stream);
        let mut reference: Option<Vec<u8>> = None;
        let mut last_look = Instant::now() - CAMERA_MIN_GAP;
        let looking = Arc::new(AtomicBool::new(false));
        let mut kind = [0u8; 1];
        while !self.stopped() && reader.read_exact(&mut kind).is_ok() {
            match kind[0] {
                b'V' => {
                    let mut on = [0u8; 1];
                    if reader.read_exact(&mut on).is_err() {
                        break;
                    }
                    reference = None;
                    if on[0] == 0 {
                        self.note("[They turned their camera off.]".to_string(), false);
                    }
                }
                b'F' => {
                    let mut dims = [0u8; 8];
                    if reader.read_exact(&mut dims).is_err() {
                        break;
                    }
                    let w = u32::from_le_bytes([dims[0], dims[1], dims[2], dims[3]]);
                    let h = u32::from_le_bytes([dims[4], dims[5], dims[6], dims[7]]);
                    let len = w as usize * h as usize * 4;
                    if len == 0 || len > 4096 * 4096 * 4 {
                        break;
                    }
                    let mut rgba = vec![0u8; len];
                    if reader.read_exact(&mut rgba).is_err() {
                        break;
                    }
                    let thumb = thumbnail(w, h, &rgba);
                    let changed = reference
                        .as_ref()
                        .is_none_or(|r| difference(r, &thumb) >= CAMERA_CHANGE);
                    if changed
                        && last_look.elapsed() >= CAMERA_MIN_GAP
                        && !looking.swap(true, Ordering::SeqCst)
                    {
                        reference = Some(thumb);
                        last_look = Instant::now();
                        let (call, looking) = (self.clone(), looking.clone());
                        thread::spawn(move || {
                            if let Some(seen) = describe_frame(w, h, &rgba) {
                                call.note(format!("[Their camera now shows: {}]", seen), false);
                            }
                            looking.store(false, Ordering::SeqCst);
                        });
                    }
                }
                _ => break,
            }
        }
    }

    /// Show `image` on Crawly's camera, or turn the camera off with None.
    fn show(&self, image: Option<&[u8]>) -> Result<(), String> {
        let mut guard = self.video.lock().unwrap_or_else(|e| e.into_inner());
        let stream = guard.as_mut().ok_or("no camera in this call")?;
        match image {
            Some(img) => {
                let rgba = camera_picture(img).ok_or("couldn't open that image")?;
                let mut msg = vec![b'F'];
                msg.extend_from_slice(&CAMERA_SIDE.to_le_bytes());
                msg.extend_from_slice(&CAMERA_SIDE.to_le_bytes());
                msg.extend_from_slice(&rgba);
                msg.extend_from_slice(&[b'E', 1]);
                stream.write_all(&msg).map_err(|e| e.to_string())
            }
            None => stream.write_all(&[b'E', 0]).map_err(|e| e.to_string()),
        }
    }

    fn log(&self, line: String) {
        self.transcript
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(line);
    }

    /// The chat's model (its override, or the default).
    fn chat_model(&self) -> String {
        let s = &self.settings;
        store::EncryptedStore::open_migrating(&s.store_path, &s.state_key, &s.state_key)
            .get(&self.chat)
            .unwrap_or(&s.model)
            .to_string()
    }

    /// The conversation: their speech and the notes become turns, the replies are spoken.
    fn converse(self: Arc<Self>) {
        let s = self.settings.clone();
        let model = self.chat_model();
        let persona = cards::CardStore::open_migrating(&s.cards_dir, &s.state_key, &s.state_key)
            .active(&self.chat);
        let chosen =
            store::EncryptedStore::open_migrating(&s.store_path, &s.state_key, &s.state_key)
                .get(&voice::key(
                    &self.chat,
                    persona.as_ref().map(|c| c.name.as_str()),
                ))
                .map(str::to_string);
        *self.voice.lock().unwrap_or_else(|e| e.into_inner()) =
            voice::choose(&self.chat, chosen.as_deref(), persona.as_ref(), &model);
        let (name, prior) = history(&self.chat);
        let name = if name.is_empty() {
            "them".to_string()
        } else {
            name
        };
        let mut turns: Vec<ChatMessage> = Vec::new();
        // Notes and words not answered yet
        let mut pending: Vec<String> =
            vec!["[The call just connected: greet them briefly.]".to_string()];
        let mut respond = true;
        let mut play_after: Vec<Vec<u8>> = Vec::new();
        while !self.stopped() {
            if respond {
                respond = false;
                let user_turn = pending.join("\n");
                pending.clear();
                turns.push(ChatMessage::new("user", &user_turn));
                match self.answer(&model, persona.as_ref(), &name, &prior, &turns) {
                    // They spoke again meanwhile: answer everything together instead
                    Ok(_) if self.has_speech() || self.hearing.load(Ordering::SeqCst) => {
                        turns.pop();
                        pending.push(user_turn);
                    }
                    Ok(reply) => {
                        turns.push(ChatMessage::new("assistant", &reply));
                        let (spoken, links) = voice::speakable(&reply, persona.is_some());
                        self.log(format!("You: {}", spoken));
                        if !links.is_empty() {
                            let _ = signal::send_message(&self.chat, &links.join("\n"));
                        }
                        self.say(&spoken);
                        for song in play_after.drain(..) {
                            self.wait_quiet();
                            self.speaker.cut.store(false, Ordering::SeqCst);
                            self.speaker.push(&song);
                        }
                    }
                    Err(e) => {
                        eprintln!("Call reply failed: {}", e);
                        turns.pop();
                        self.say("Sorry, I lost my train of thought. Say that again?");
                    }
                }
                if self.hang_up.load(Ordering::SeqCst) {
                    self.wait_quiet();
                    let _ = signal::hangup_call(self.id);
                    self.stop();
                }
                continue;
            }
            let Some(input) = self.next_input() else {
                continue;
            };
            match input {
                Input::Speech(pcm) => {
                    let heard = voice::transcribe(&audio::call_pcm_to_wav16k(&pcm));
                    match heard {
                        Ok(text) if text.chars().filter(|c| c.is_alphanumeric()).count() >= 2 => {
                            self.log(format!("They: {}", text));
                            pending.push(text);
                            respond = true;
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("Speech recognition failed: {}", e),
                    }
                }
                Input::Note {
                    text,
                    respond: r,
                    then_play,
                } => {
                    self.log(text.chars().take(400).collect());
                    pending.push(text);
                    respond |= r;
                    play_after.extend(then_play);
                }
            }
            // Take in everything that's already waiting before answering
            if respond && self.has_input() {
                continue;
            }
        }
        // Notes nobody answered still belong in the record
        let transcript = self
            .transcript
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .join("\n");
        let _ = self.show(None);
        if !transcript.is_empty() {
            FINISHED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((self.chat.clone(), transcript));
        }
    }

    fn has_speech(&self) -> bool {
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|i| matches!(i, Input::Speech(_)))
    }

    fn has_input(&self) -> bool {
        !self
            .inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn next_input(&self) -> Option<Input> {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if inbox.is_empty() {
            inbox = self
                .wake
                .wait_timeout(inbox, Duration::from_millis(200))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        inbox.pop_front()
    }

    fn wait_quiet(&self) {
        while self.speaker.busy() && !self.stopped() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn say(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.speaker.cut.store(false, Ordering::SeqCst);
        let voice = *self.voice.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = voice::speak(text, voice, |pcm| self.speaker.push(pcm) && !self.stopped()) {
            eprintln!("Speaking failed: {}", e);
        }
    }

    /// The model's next words, in the persona when there is one.
    fn answer(
        self: &Arc<Self>,
        model: &str,
        persona: Option<&tavern::Card>,
        name: &str,
        prior: &[ChatMessage],
        turns: &[ChatMessage],
    ) -> Result<String, String> {
        let history: Vec<ChatMessage> = prior.iter().chain(turns.iter()).cloned().collect();
        let me = self.settings.bot_name.clone();
        let messages = match persona {
            Some(card) => {
                let notes = format!(
                    "{} In this private Signal chat you, {}, are the one people reach as {}: you \
                     have its tools (web search, images, songs and more) and use them yourself, \
                     staying in character.",
                    call_rules(),
                    card.display_name(),
                    me
                );
                let setting = tavern::Setting {
                    user: name,
                    group: false,
                    notes: &notes,
                };
                card.build_messages(&setting, &history)
            }
            None => {
                let mut m = vec![ChatMessage::new(
                    "system",
                    &format!("{}\n\n{}", self.settings.dm_prompt, call_rules()),
                )];
                m.extend(history);
                m
            }
        };
        let context: String = messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let call = self.clone();
        let run = move |name: &str, args: &str| call.tool(name, args, &context);
        let hooks = agent::Hooks {
            extra_tools: call_tools(),
            tweak: &add_chat_note,
            run: &run,
        };
        let reply = agent::complete_with(model, &messages, None, &self.chat, &hooks)?;
        Ok(match persona {
            Some(card) => card.clean_reply(&reply),
            None => reply,
        })
    }

    /// Call-only tools, and the slow ones moved to the background. None: run it normally.
    fn tool(self: &Arc<Self>, name: &str, arguments: &str, context: &str) -> Option<String> {
        let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
        let text = |k: &str| args[k].as_str().unwrap_or("").trim().to_string();
        match name {
            "show_on_camera" => Some(if text("what") == "off" {
                match self.show(None) {
                    Ok(()) => "Your camera is off.".to_string(),
                    Err(e) => format!("Couldn't: {}.", e),
                }
            } else {
                match agent::chat_image(&self.chat) {
                    Some(img) => match self.show(Some(&img)) {
                        Ok(()) => "It's on your camera now.".to_string(),
                        Err(e) => format!("Couldn't show it: {}.", e),
                    },
                    None => "There's no image in this chat yet: make one first.".to_string(),
                }
            }),
            "send_to_chat" => Some(match signal::send_message(&self.chat, &text("text")) {
                Ok(()) => "Sent to their chat.".to_string(),
                Err(e) => format!("Sending failed: {}", e),
            }),
            "end_call" => {
                self.hang_up.store(true, Ordering::SeqCst);
                Some("The call ends after you say goodbye.".to_string())
            }
            // Quick ones, or ones that only make sense right away
            "view_image" | "load_skill" | "read_skill_file" | "set_profile_picture" => None,
            _ => Some(self.background(name, args, arguments, context)),
        }
    }

    fn background(self: &Arc<Self>, name: &str, args: Value, raw: &str, context: &str) -> String {
        if name == "generate_song" && self.song_running.swap(true, Ordering::SeqCst) {
            return "A song is already being made; wait for it.".to_string();
        }
        if self.jobs.fetch_add(1, Ordering::SeqCst) >= MAX_JOBS {
            self.jobs.fetch_sub(1, Ordering::SeqCst);
            if name == "generate_song" {
                self.song_running.store(false, Ordering::SeqCst);
            }
            return "Too much is running already; wait for the results first.".to_string();
        }
        let what = match name {
            "generate_image" => "The image is being made in the background (up to a minute)",
            "generate_song" => "The song is being made in the background (a minute or two)",
            _ => "This runs in the background",
        };
        let call = self.clone();
        let (name, raw, context) = (name.to_string(), raw.to_string(), context.to_string());
        thread::spawn(move || {
            let note = args["chat_note"].as_str().unwrap_or("").trim().to_string();
            let input = match name.as_str() {
                "generate_image" => call.make_image(&args, &note),
                "generate_song" => {
                    let input = call.make_song(&args, &note);
                    call.song_running.store(false, Ordering::SeqCst);
                    input
                }
                _ => {
                    let result = agent::execute_detached(&name, &raw, &call.chat, &context);
                    Input::Note {
                        text: format!("[Result of your {} call ({}): {}]", name, raw, result),
                        respond: true,
                        then_play: None,
                    }
                }
            };
            call.jobs.fetch_sub(1, Ordering::SeqCst);
            if !call.stopped() {
                call.post(input);
            }
        });
        format!(
            "{}; its result arrives as a note. Meanwhile tell them in a few words and keep the \
             conversation going.",
            what
        )
    }

    fn make_image(&self, args: &Value, note: &str) -> Input {
        let text = match agent::create_image(&self.chat, args) {
            Ok((png, seen)) => {
                let sent = agent::send_image(&self.chat, note, &png);
                let shown = self.show(Some(&png));
                self.record_delivery(sent.is_ok(), "an image you made");
                format!(
                    "[The image is ready. {} {} A careful look at it: {}]",
                    match shown {
                        Ok(()) => "It's on your camera.",
                        Err(_) => "Showing it on your camera failed.",
                    },
                    if sent.is_ok() {
                        "It's in their chat."
                    } else {
                        "Sending it to their chat failed: it is NOT there."
                    },
                    seen.unwrap_or_else(|| "(couldn't look)".to_string())
                )
            }
            Err(e) => format!("[Making the image failed: {}. Nothing was sent.]", e),
        };
        Input::Note {
            text,
            respond: true,
            then_play: None,
        }
    }

    fn make_song(&self, args: &Value, note: &str) -> Input {
        match agent::create_song(&self.chat, args, &self.chat_model()) {
            Ok(song) => {
                let pcm = audio::to_call_pcm(&song);
                let title = args["title"].as_str().unwrap_or("");
                let sent = agent::send_song(&self.chat, note, title, song).is_ok();
                self.record_delivery(sent, "a song you made");
                Input::Note {
                    text: format!(
                        "[The song is ready. {}{}]",
                        if sent {
                            "It's in their chat."
                        } else {
                            "Sending it to their chat failed: it is NOT there."
                        },
                        if pcm.is_some() {
                            " It plays in the call right after your next words."
                        } else {
                            ""
                        }
                    ),
                    respond: true,
                    then_play: pcm,
                }
            }
            Err(e) => Input::Note {
                text: format!("[Making the song failed: {}. Nothing was sent.]", e),
                respond: true,
                then_play: None,
            },
        }
    }

    /// Something finished after the call ended goes into the chat's conversation instead.
    fn record_delivery(&self, sent: bool, what: &str) {
        if self.stopped() {
            let note = if sent {
                format!(
                    "(After the call, you sent {} (asked for in the call) to the chat.)",
                    what
                )
            } else {
                format!(
                    "(After the call, sending {} to the chat failed: it isn't there.)",
                    what
                )
            };
            agent::note_delivered(&self.chat, &note);
        }
    }
}

/// How to behave on the phone.
fn call_rules() -> &'static str {
    "You are on a live Signal call with them right now. They hear you through text-to-speech \
     and you hear them through speech recognition, which can mishear, so read their words \
     generously. Talk like on the phone: short, natural spoken sentences, one or two at a \
     time, in their language; no lists, markdown, emoji, links or stage directions. Slow tools \
     (searching, reading pages, images, songs) run in the background: start them, say in a few \
     words that you're on it, and keep talking; the result arrives later as a [note], and then \
     you tell them what it says, without announcing it again. Images you make appear on your camera and in their chat; songs go to their \
     chat and play in the call. Use send_to_chat for anything better read than heard (links, \
     lists, addresses, recipes). Notes in [brackets] come from the system, not from them; \
     [Their camera now shows: ...] notes describe their camera, so you can see what they show \
     you. When they say goodbye, say it back naturally and use end_call; don't mention \
     hanging up."
}

fn call_tools() -> Vec<Value> {
    vec![
        json!({"type": "function", "function": {"name": "show_on_camera",
            "description": "Show the last image in this chat on your camera in the call, or turn your camera off.",
            "parameters": {"type": "object", "properties": {"what": {"type": "string", "enum": ["last_image", "off"]}}, "required": ["what"]}}}),
        json!({"type": "function", "function": {"name": "send_to_chat",
            "description": "Send them a text message in your chat during the call (links, lists, details to keep).",
            "parameters": {"type": "object", "properties": {"text": {"type": "string", "description": "The message, markdown allowed"}}, "required": ["text"]}}}),
        json!({"type": "function", "function": {"name": "end_call",
            "description": "Hang up after your goodbye, when the conversation is over.",
            "parameters": {"type": "object", "properties": {}}}}),
    ]
}

/// Images and songs from a call go to the chat too, with a line saying what they are.
fn add_chat_note(tool: &mut Value) {
    let f = &mut tool["function"];
    if !matches!(f["name"].as_str(), Some("generate_image" | "generate_song")) {
        return;
    }
    f["parameters"]["properties"]["chat_note"] = json!({"type": "string",
        "description": "One or two sentences to them (you/your) for their chat: what this is and why you made it during the call, so they remember later"});
    if let Some(req) = f["parameters"]["required"].as_array_mut() {
        req.push(json!("chat_note"));
    }
}

/// The tunnel's socket, once it's there (it may take a moment).
fn connect(path: &str, call: &Call) -> Option<UnixStream> {
    for _ in 0..100 {
        if call.stopped() {
            return None;
        }
        if let Ok(s) = UnixStream::connect(path) {
            return Some(s);
        }
        thread::sleep(Duration::from_millis(100));
    }
    None
}

/// Writes all of `buf` to a non-blocking socket.
fn write_all(stream: &mut UnixStream, mut buf: &[u8]) -> std::io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(200);
    while !buf.is_empty() {
        match stream.write(buf) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

enum Heard {
    Nothing,
    /// Still talking, for this many windows
    Talking(usize),
    Utterance(Vec<u8>),
}

/// Cuts call audio into utterances by loudness, against the line's own noise floor.
struct Vad {
    floor: f32,
    loud_run: usize,
    pre: VecDeque<Vec<u8>>,
    speech: Vec<u8>,
    windows: usize,
    quiet: usize,
    active: bool,
}

impl Default for Vad {
    fn default() -> Self {
        Vad {
            floor: 100.0,
            loud_run: 0,
            pre: VecDeque::new(),
            speech: Vec::new(),
            windows: 0,
            quiet: 0,
            active: false,
        }
    }
}

impl Vad {
    fn speaking(&self) -> bool {
        self.active
    }

    fn push(&mut self, window: &[u8]) -> Heard {
        let level = rms(window);
        let threshold = (self.floor * 3.0).max(500.0);
        let loud = level > threshold;
        if !self.active {
            self.floor = (self.floor * 0.98 + level * 0.02).clamp(30.0, 3000.0);
            self.pre.push_back(window.to_vec());
            if self.pre.len() > PRE_ROLL {
                self.pre.pop_front();
            }
            self.loud_run = if loud { self.loud_run + 1 } else { 0 };
            if self.loud_run >= START_WINDOWS {
                self.active = true;
                self.speech = self.pre.drain(..).flatten().collect();
                self.windows = self.loud_run;
                self.quiet = 0;
                return Heard::Talking(self.windows);
            }
            return Heard::Nothing;
        }
        self.speech.extend_from_slice(window);
        self.windows += 1;
        self.quiet = if level > threshold * 0.6 {
            0
        } else {
            self.quiet + 1
        };
        if self.quiet >= END_SILENCE || self.windows >= MAX_SPEECH {
            self.active = false;
            self.loud_run = 0;
            let voiced = self.windows.saturating_sub(self.quiet);
            let pcm = std::mem::take(&mut self.speech);
            return if voiced >= MIN_SPEECH {
                Heard::Utterance(pcm)
            } else {
                Heard::Nothing
            };
        }
        Heard::Talking(self.windows.saturating_sub(self.quiet))
    }
}

fn rms(window: &[u8]) -> f32 {
    let n = window.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let sum: f64 = window
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| {
            let v = i16::from_le_bytes(*b) as f64;
            v * v
        })
        .sum();
    (sum / n as f64).sqrt() as f32
}

/// A 32×18 grayscale copy of an RGBA frame, for change detection.
fn thumbnail(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    const TW: u32 = 32;
    const TH: u32 = 18;
    let mut out = Vec::with_capacity((TW * TH) as usize);
    for ty in 0..TH {
        for tx in 0..TW {
            let (x0, x1) = (tx * w / TW, ((tx + 1) * w / TW).max(tx * w / TW + 1));
            let (y0, y1) = (ty * h / TH, ((ty + 1) * h / TH).max(ty * h / TH + 1));
            let (mut sum, mut count) = (0u64, 0u64);
            // Every other pixel is plenty
            for y in (y0..y1.min(h)).step_by(2) {
                for x in (x0..x1.min(w)).step_by(2) {
                    let i = ((y * w + x) * 4) as usize;
                    if let Some(p) = rgba.get(i..i + 3) {
                        sum += (p[0] as u64 * 3 + p[1] as u64 * 6 + p[2] as u64) / 10;
                        count += 1;
                    }
                }
            }
            out.push(sum.checked_div(count).unwrap_or(0) as u8);
        }
    }
    out
}

/// Mean absolute difference of two thumbnails (0-255).
fn difference(a: &[u8], b: &[u8]) -> u32 {
    if a.len() != b.len() || a.is_empty() {
        return 255;
    }
    let total: u32 = a
        .iter()
        .zip(b)
        .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs())
        .sum();
    total / a.len() as u32
}

fn describe_frame(w: u32, h: u32, rgba: &[u8]) -> Option<String> {
    let size = format!("{}x{}", w, h);
    let jpeg = audio::ffmpeg(
        rgba,
        &[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &size,
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-q:v",
            "4",
            "-f",
            "mjpeg",
            "pipe:1",
        ],
    )?;
    agent::describe(
        &jpeg,
        "This is a live frame from the camera of the person you're on a video call with. \
         Describe what it shows in two or three sentences: who or what is in view, what they're \
         doing or holding, the setting, and any readable text (quote it).",
    )
}

/// `image` letterboxed into Crawly's square camera picture, as RGBA.
fn camera_picture(image: &[u8]) -> Option<Vec<u8>> {
    let side = CAMERA_SIDE.to_string();
    let filter = format!(
        "scale={s}:{s}:force_original_aspect_ratio=decrease,pad={s}:{s}:(ow-iw)/2:(oh-ih)/2",
        s = side
    );
    let rgba = audio::ffmpeg(
        image,
        &[
            "-i",
            "pipe:0",
            "-vf",
            &filter,
            "-frames:v",
            "1",
            "-pix_fmt",
            "rgba",
            "-f",
            "rawvideo",
            "pipe:1",
        ],
    )?;
    (rgba.len() == (CAMERA_SIDE * CAMERA_SIDE * 4) as usize).then_some(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(windows: usize, amp: f32) -> Vec<u8> {
        (0..windows * WINDOW / 2)
            .flat_map(|i| (((i as f32 * 0.07).sin() * amp) as i16).to_le_bytes())
            .collect()
    }

    fn feed(vad: &mut Vad, pcm: &[u8]) -> Vec<Heard> {
        pcm.chunks(WINDOW).map(|w| vad.push(w)).collect()
    }

    #[test]
    fn test_vad_finds_one_utterance_between_silences() {
        let mut vad = Vad::default();
        let mut audio = tone(50, 0.0);
        audio.extend(tone(80, 6000.0));
        audio.extend(tone(END_SILENCE + 5, 0.0));
        let heard = feed(&mut vad, &audio);
        let utterances: Vec<usize> = heard
            .iter()
            .filter_map(|h| match h {
                Heard::Utterance(pcm) => Some(pcm.len()),
                _ => None,
            })
            .collect();
        assert_eq!(utterances.len(), 1);
        assert!(utterances[0] >= 80 * WINDOW);
        assert!(!vad.speaking());
    }

    #[test]
    fn test_vad_ignores_clicks() {
        let mut vad = Vad::default();
        let mut audio = tone(5, 9000.0);
        audio.extend(tone(END_SILENCE + 5, 0.0));
        assert!(feed(&mut vad, &audio)
            .iter()
            .all(|h| !matches!(h, Heard::Utterance(_))));
    }

    #[test]
    fn test_camera_change_detection() {
        let gray = |v: u8| vec![v; 64 * 36 * 4];
        let a = thumbnail(64, 36, &gray(100));
        assert_eq!(a.len(), 32 * 18);
        assert_eq!(difference(&a, &thumbnail(64, 36, &gray(104))), 4);
        assert!(difference(&a, &thumbnail(64, 36, &gray(200))) >= CAMERA_CHANGE);
    }

    #[test]
    fn test_chat_note_added_to_image_and_song_tools() {
        let mut t = json!({"type": "function", "function": {"name": "generate_image",
            "parameters": {"type": "object", "properties": {"prompt": {}}, "required": ["prompt"]}}});
        add_chat_note(&mut t);
        assert_eq!(
            t["function"]["parameters"]["required"],
            json!(["prompt", "chat_note"])
        );
        let mut other = json!({"function": {"name": "web_search", "parameters": {}}});
        add_chat_note(&mut other);
        assert!(other["function"]["parameters"]["properties"].is_null());
    }

    #[test]
    fn test_camera_picture_is_square_rgba_when_ffmpeg_installed() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let rgba = vec![200u8; 64 * 32 * 4];
        let png = audio::ffmpeg(
            &rgba,
            &[
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                "64x32",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-c:v",
                "png",
                "pipe:1",
            ],
        )
        .unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        let pic = camera_picture(&png).unwrap();
        assert_eq!(pic.len(), 960 * 960 * 4);
        // Letterboxed: black above, the picture in the middle
        assert_eq!(pic[0..4], [0, 0, 0, 255]);
        let mid = (480 * 960 + 480) * 4;
        assert_eq!(pic[mid], 200);
    }
}

/// A whole call against a fake signal-cli and a fake tunnel, with real speech and models:
/// CALL_TEST_WEBUI=127.0.0.1:3000 CALL_TEST_WEBUI_KEY=... OPENROUTER_API_KEY=... \
///   cargo test --bin signal-bot-crawly -- --ignored call_end_to_end --nocapture
#[cfg(test)]
mod end_to_end {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    fn env(k: &str) -> String {
        std::env::var(k).unwrap_or_else(|_| panic!("{} not set", k))
    }

    /// Speech for `text` as call audio.
    fn said(text: &str) -> Vec<u8> {
        let mut pcm = Vec::new();
        voice::speak(text, voice::default_voice(), |c| {
            pcm.extend_from_slice(c);
            true
        })
        .unwrap();
        pcm
    }

    #[test]
    #[ignore]
    fn call_end_to_end() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!("crawly-call-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rpc_path = dir.join("rpc.sock");
        let audio_path = dir.join("call.sock");
        let video_path = dir.join("call.sock.video");
        let (host, port) =
            crate::http::parse_url(&format!("http://{}", env("CALL_TEST_WEBUI"))).unwrap();
        agent::init(agent::Settings {
            webui_host: host,
            webui_port: port,
            webui_api_key: env("CALL_TEST_WEBUI_KEY"),
            image_api_url: std::env::var("CALL_TEST_IMAGE_API").unwrap_or_default(),
            image_api_key: std::env::var("CALL_TEST_IMAGE_KEY").unwrap_or_default(),
            image_model: "qwen-image-3-uncensored".to_string(),
            image_models: Vec::new(),
            mcp_config: "/nonexistent".to_string(),
            vision_model: std::env::var("CALL_TEST_VISION")
                .unwrap_or_else(|_| "moonshotai/kimi-k3.1-pro".to_string()),
            audio_model: String::new(),
            song_api_url: String::new(),
            song_api_key: String::new(),
            song_models: Vec::new(),
            attachments_dir: dir.to_string_lossy().into_owned(),
            session_key: "k".to_string(),
            admins: Vec::new(),
        });
        voice::init(voice::Settings {
            api_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: env("OPENROUTER_API_KEY"),
            stt_model: "mistralai/voxtral-mini-transcribe-3-0".to_string(),
            tts_voice: "jessica".to_string(),
        });

        // Fake signal-cli: call events on the first connection, sends on the second
        let listener = UnixListener::bind(&rpc_path).unwrap();
        let socket = format!("unix:{}", audio_path.display());
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sent_in = sent.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let socket = socket.clone();
                let sent = sent_in.clone();
                thread::spawn(move || {
                    let mut w = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("").to_string();
                        let result = match method.as_str() {
                            "acceptCall" => json!({"callId": 7, "inputDeviceName": socket}),
                            "send" => {
                                sent.lock().unwrap().push(req["params"].clone());
                                json!({"timestamp": 1})
                            }
                            _ => json!({}),
                        };
                        let res = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        w.write_all(format!("{}\n", res).as_bytes()).unwrap();
                        if method == "subscribeCallEvents" {
                            for state in ["RINGING_INCOMING", "CONNECTED"] {
                                let ev = json!({"jsonrpc": "2.0", "method": "callEvent", "params": {
                                    "subscription": 0, "result": {"callId": 7, "state": state,
                                    "number": "+15550001111", "isOutgoing": false,
                                    "inputDeviceName": socket}}});
                                w.write_all(format!("{}\n", ev).as_bytes()).unwrap();
                                thread::sleep(Duration::from_millis(300));
                            }
                        }
                    }
                });
            }
        });
        // Fake tunnel
        let audio = UnixListener::bind(&audio_path).unwrap();
        let video = UnixListener::bind(&video_path).unwrap();

        // A persona for the caller's chat, like one picked with `persona 1`
        let cards_dir = dir.join("cards").to_string_lossy().into_owned();
        if std::env::var("CALL_TEST_PERSONA").is_ok() {
            use base64::prelude::*;
            let json = r#"{"spec":"chara_card_v2","data":{"name":"Captain Barnacle","description":"{{char}} is a grumpy old pirate captain who talks like a pirate (arr, matey, ye) and calls everyone landlubber.","first_mes":"Arr."}}"#;
            let mut text = b"chara\0".to_vec();
            text.extend(BASE64_STANDARD.encode(json).bytes());
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            for (kind, data) in [(&b"tEXt"[..], text), (&b"IEND"[..], Vec::new())] {
                png.extend((data.len() as u32).to_be_bytes());
                png.extend(kind);
                png.extend(&data);
                png.extend([0u8; 4]);
            }
            let mut store = cards::CardStore::open_migrating(&cards_dir, "k", "k");
            store.add("+15550001111", &png).unwrap();
            store.set_persona("+15550001111", 1).unwrap();
        }
        let endpoint = rpc::Endpoint::Unix(rpc_path.to_string_lossy().into_owned());
        let _ = signal::connect(&endpoint, Duration::from_millis(200));
        start(Settings {
            endpoint,
            dm_allow: vec!["*".to_string()],
            model: std::env::var("CALL_TEST_MODEL")
                .unwrap_or_else(|_| "deepseek/deepseek-v4.1-flash-abliterated:floor".to_string()),
            bot_name: "Crawly".to_string(),
            dm_prompt: "You are Crawly, a helpful assistant.".to_string(),
            store_path: dir.join("state.enc").to_string_lossy().into_owned(),
            cards_dir,
            state_key: "k".to_string(),
        });
        let (mut a, _) = audio.accept().unwrap();
        let (mut v, _) = video.accept().unwrap();
        let reader = a.try_clone().unwrap();
        let heard = Arc::new(Mutex::new(Vec::<u8>::new()));
        let heard_in = heard.clone();
        thread::spawn(move || {
            let mut reader = reader;
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                heard_in.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        // Our "camera": a red frame
        let mut frame = vec![b'F'];
        frame.extend_from_slice(&64u32.to_le_bytes());
        frame.extend_from_slice(&36u32.to_le_bytes());
        frame.extend((0..64 * 36).flat_map(|_| [220u8, 20, 20, 255]));
        v.write_all(&frame).unwrap();

        let speak_into = |a: &mut UnixStream, pcm: &[u8]| {
            for w in pcm.chunks(WINDOW) {
                a.write_all(w).unwrap();
                thread::sleep(Duration::from_millis(10));
            }
            // The end of speech is heard after 0.7 s of this
            for _ in 0..70 {
                a.write_all(&[0u8; WINDOW]).unwrap();
                thread::sleep(Duration::from_millis(10));
            }
        };
        let take_heard = |secs: u64| {
            let begun = Instant::now();
            let deadline = begun + Duration::from_secs(secs);
            let mut first: Option<Duration> = None;
            let mut last_len = 0;
            let mut still = 0;
            while Instant::now() < deadline {
                thread::sleep(Duration::from_millis(500));
                let len = heard.lock().unwrap().len();
                if len > 0 && first.is_none() {
                    first = Some(begun.elapsed());
                    eprintln!(
                        "first audio {:?} after they stopped talking",
                        first.unwrap()
                    );
                }
                if len > 0 && len == last_len {
                    still += 1;
                    if still >= 4 {
                        break;
                    }
                } else {
                    still = 0;
                }
                last_len = len;
            }
            let pcm = std::mem::take(&mut *heard.lock().unwrap());
            if pcm.is_empty() {
                return String::new();
            }
            voice::transcribe(&audio::call_pcm_to_wav16k(&pcm)).unwrap()
        };

        let greeting = take_heard(40);
        eprintln!("greeting: {}", greeting);
        assert!(!greeting.is_empty(), "no greeting");

        let started = Instant::now();
        speak_into(
            &mut a,
            &said("What is two plus two? And what colour is my camera showing?"),
        );
        let answer = take_heard(60);
        eprintln!("answer after {:?}: {}", started.elapsed(), answer);
        assert!(!answer.is_empty(), "no answer");

        if std::env::var("CALL_TEST_IMAGE_API").is_ok() {
            // Crawly's camera: what it shows comes back on the video socket
            let shown = Arc::new(AtomicBool::new(false));
            let shown_in = shown.clone();
            let mut vr = v.try_clone().unwrap();
            thread::spawn(move || {
                let mut kind = [0u8; 1];
                while vr.read_exact(&mut kind).is_ok() {
                    match kind[0] {
                        b'F' => {
                            let mut dims = [0u8; 8];
                            vr.read_exact(&mut dims).unwrap();
                            let mut px = vec![0u8; 960 * 960 * 4];
                            vr.read_exact(&mut px).unwrap();
                        }
                        b'E' => {
                            let mut on = [0u8; 1];
                            vr.read_exact(&mut on).unwrap();
                            if on[0] == 1 {
                                shown_in.store(true, Ordering::SeqCst);
                            }
                        }
                        _ => break,
                    }
                }
            });
            let started = Instant::now();
            speak_into(
                &mut a,
                &said("Make me a picture of a fluffy orange cat wearing sunglasses, and look up today's weather in Prague."),
            );
            eprintln!("right away: {}", take_heard(30));
            eprintln!("spoken within {:?}", started.elapsed());
            for _ in 0..3 {
                let more = take_heard(120);
                eprintln!("later ({:?}): {}", started.elapsed(), more);
                if shown.load(Ordering::SeqCst)
                    && sent
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|m| m["attachments"].is_array())
                {
                    break;
                }
            }
            assert!(
                shown.load(Ordering::SeqCst),
                "the image never went on camera"
            );
            let captions: Vec<String> = sent
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["attachments"].is_array())
                .map(|m| m["message"].as_str().unwrap_or("").to_string())
                .collect();
            eprintln!("sent with a caption: {:?}", captions);
            assert!(!captions.is_empty(), "the image never went to the chat");
        }
        speak_into(&mut a, &said("Okay, thanks, bye!"));
        let bye = take_heard(40);
        eprintln!("goodbye: {}", bye);
        let sent = sent.lock().unwrap();
        eprintln!("chat messages: {}", sent.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
