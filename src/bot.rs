//! The event loop: notifications from signal-cli in, replies out.

use crate::config;
use crate::memory;
use crate::rpc::{Event, Rpc};
use crate::scheduler;
use crate::signal::{self, Message, Thread};
use crate::store;
use crate::webui;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// How long `Rpc::next_event` blocks before periodic work gets a turn.
pub const TICK: Duration = Duration::from_secs(1);
/// Stay mode answers a burst of messages once, after the group goes quiet this long.
const STAY_DEBOUNCE: Duration = Duration::from_secs(4);
/// Minimum gap between group-list refreshes triggered by an unknown group id.
const GROUP_REFRESH_MIN_GAP: Duration = Duration::from_secs(30);
/// Declined messages logged per run, enough to debug a setup without filling the journal.
const DECLINED_LOG_LIMIT: u32 = 8;

/// Set while an image worker runs; image generation is one at a time.
static IMAGE_BUSY: AtomicBool = AtomicBool::new(false);

/// A reply produced off the event loop.
pub enum Outgoing {
    Text(String),
    Image { caption: String, png: Vec<u8> },
}

pub struct Bot {
    config: config::Config,
    rpc: Rpc,
    /// Account number and UUID: messages from these are ours, mentions of them address us.
    own_ids: Vec<String>,
    groups: Vec<signal::Group>,
    last_group_refresh: Instant,
    /// Group id -> messages since the last summary. Memory only, by design.
    pending: HashMap<String, Vec<Message>>,
    /// Timestamp -> message, for following reply chains.
    archive: HashMap<i64, Message>,
    group_models: store::EncryptedStore,
    sessions: memory::SessionManager,
    /// Group id -> lines not yet shown to the stay session, and when the last arrived.
    stay_pending: HashMap<String, (Vec<String>, Instant)>,
    next_scheduled: u64,
    worker_tx: Sender<(Thread, Vec<Outgoing>)>,
    worker_rx: Receiver<(Thread, Vec<Outgoing>)>,
    declined_logged: u32,
}

impl Bot {
    pub fn new(config: config::Config, mut rpc: Rpc) -> Self {
        match signal::subscribe(&mut rpc) {
            Ok(()) => println!("Subscribed to messages (manual receive mode)"),
            Err(e) => println!("Not subscribing ({}); assuming --receive-mode=on-start", e),
        }
        let mut config = config;
        if config.bot_uuid.is_empty() {
            config.bot_uuid = account_uuid(&mut rpc, &config.signal_phone).unwrap_or_default();
        }
        if config.bot_uuid.is_empty() {
            println!("Bot UUID unknown: mentions are matched by number only (set BOT_UUID)");
        } else {
            println!("Bot UUID: {}", config.bot_uuid);
        }
        let own_ids = vec![config.signal_phone.clone(), config.bot_uuid.clone()];
        let groups = signal::list_groups(&mut rpc).unwrap_or_else(|e| {
            eprintln!("Could not list groups: {}", e);
            Vec::new()
        });
        println!(
            "Member of {} group(s): {}",
            groups.len(),
            groups
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let group_models = store::EncryptedStore::open(&config.store_path, &config.webui_api_key);
        println!("State store: {}", config.store_path);
        let next_scheduled = scheduler::next_run_timestamp(config.schedule);
        println!("Next scheduled run at UNIX {}", next_scheduled);
        let (worker_tx, worker_rx) = mpsc::channel();
        Bot {
            config,
            rpc,
            own_ids,
            groups,
            last_group_refresh: Instant::now(),
            pending: HashMap::new(),
            archive: HashMap::new(),
            group_models,
            sessions: memory::SessionManager::new(),
            stay_pending: HashMap::new(),
            next_scheduled,
            worker_tx,
            worker_rx,
            declined_logged: 0,
        }
    }

    pub fn run(&mut self) -> Result<(), String> {
        loop {
            self.step()?;
        }
    }

    /// Handle exactly one incoming message, then return. For smoke tests.
    pub fn run_once(&mut self) -> Result<(), String> {
        while !self.step()? {}
        // Let a reply from a worker thread go out before exiting.
        while IMAGE_BUSY.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(200));
        }
        self.tick();
        Ok(())
    }

    /// Wait up to one tick for a notification and handle it, then run periodic
    /// work. Returns whether a message was handled.
    pub fn step(&mut self) -> Result<bool, String> {
        let handled = match self.rpc.next_event()? {
            Event::Notification(n) => self.on_notification(&n),
            Event::Idle => false,
        };
        self.tick();
        Ok(handled)
    }

    fn on_notification(&mut self, n: &crate::json::Value) -> bool {
        let Some(env) = signal::envelope(n) else {
            return false;
        };
        let own: Vec<&str> = self.own_ids.iter().map(String::as_str).collect();
        let Some(msg) = signal::parse_envelope(env, &own) else {
            return false;
        };
        self.on_message(msg);
        true
    }

    fn on_message(&mut self, msg: Message) {
        self.archive.insert(msg.timestamp, msg.clone());
        // Cap archive size to prevent unbounded growth (keep last ~10k messages)
        if self.archive.len() > 12000 {
            let mut timestamps: Vec<i64> = self.archive.keys().copied().collect();
            timestamps.sort();
            for ts in timestamps.iter().take(self.archive.len() - 10000) {
                self.archive.remove(ts);
            }
        }

        let thread = msg.thread();
        match &msg.group_id {
            Some(group_id) => {
                if self.group(group_id).is_none() {
                    self.refresh_groups(GROUP_REFRESH_MIN_GAP);
                }
                if msg.mentions_bot {
                    self.acknowledge(&msg);
                    let cmd = extract_command(&msg.text, &msg.quote);
                    self.dispatch(&thread, group_id.clone(), cmd);
                    return;
                }
                if self.sessions.is_stay_active(group_id) {
                    let entry = self
                        .stay_pending
                        .entry(group_id.clone())
                        .or_insert_with(|| (Vec::new(), Instant::now()));
                    entry.0.push(speaker_line(&msg));
                    entry.1 = Instant::now();
                }
                self.pending.entry(group_id.clone()).or_default().push(msg);
            }
            None => {
                if !self.dm_allowed(&msg.sender) {
                    self.note_declined(&format!("DM from {} who is not in DM_ALLOW", msg.sender));
                    return;
                }
                self.acknowledge(&msg);
                match extract_command(&msg.text, &msg.quote) {
                    Command::Unknown => self.dm_chat(&thread, &msg.sender, &msg.text),
                    cmd => self.dispatch(&thread, msg.sender.clone(), cmd),
                }
            }
        }
    }

    fn dm_allowed(&self, sender: &str) -> bool {
        self.config
            .dm_allow
            .iter()
            .any(|a| a == "*" || a.eq_ignore_ascii_case(sender))
    }

    /// Why a message got no reply. Silence otherwise looks exactly like a
    /// message that never arrived.
    fn note_declined(&mut self, reason: &str) {
        if self.declined_logged >= DECLINED_LOG_LIMIT {
            return;
        }
        self.declined_logged += 1;
        eprintln!("No reply: {}", reason);
        if self.declined_logged == DECLINED_LOG_LIMIT {
            eprintln!("(further declined messages will not be logged)");
        }
    }

    /// Read receipt and typing indicator, so the sender knows it was picked up.
    fn acknowledge(&mut self, msg: &Message) {
        if self.config.read_receipts {
            signal::read_receipt(&mut self.rpc, &msg.sender, msg.timestamp);
        }
        signal::typing(&mut self.rpc, &msg.thread(), false);
    }

    fn group(&self, id: &str) -> Option<&signal::Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    fn group_name(&self, id: &str) -> String {
        self.group(id)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "this group".to_string())
    }

    fn refresh_groups(&mut self, min_gap: Duration) {
        if self.last_group_refresh.elapsed() < min_gap {
            return;
        }
        self.last_group_refresh = Instant::now();
        match signal::list_groups(&mut self.rpc) {
            Ok(groups) => {
                if groups.len() != self.groups.len() {
                    println!(
                        "Groups updated: {} -> {} group(s)",
                        self.groups.len(),
                        groups.len()
                    );
                }
                self.groups = groups;
            }
            Err(e) => eprintln!("Group refresh failed: {}", e),
        }
    }

    /// Model for a group or DM sender.
    fn model_for(&self, key: &str) -> String {
        self.group_models
            .get(key)
            .unwrap_or(self.config.model.as_str())
            .to_string()
    }

    /// `key` is the group id, or the sender for a DM: it indexes per-chat state.
    fn dispatch(&mut self, thread: &Thread, key: String, cmd: Command) {
        let is_dm = matches!(thread, Thread::Dm(_));
        let context_name = if is_dm {
            "DM".to_string()
        } else {
            self.group_name(&key)
        };
        println!("Command in '{}'", context_name);
        let config = &self.config;
        let rpc = &mut self.rpc;

        match cmd {
            Command::Help => {
                let current_model = self.group_models.get(&key).unwrap_or(config.model.as_str());
                say(rpc, thread, &help_text(is_dm, current_model));
            }
            Command::Models => match webui::list_models(
                &config.webui_host,
                config.webui_port,
                &config.webui_api_key,
            ) {
                Ok(models) => {
                    let current = self.group_models.get(&key).unwrap_or(config.model.as_str());
                    let list: String = models
                        .iter()
                        .map(|m| {
                            if m == current {
                                format!("  *{}* _(active)_", m)
                            } else {
                                format!("  {}", m)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    say(
                        rpc,
                        thread,
                        &format!(
                            "**Available models:**\n\n{}\n\n_Use: @bot use <model>_",
                            list
                        ),
                    );
                }
                Err(e) => {
                    say(rpc, thread, &format!("Failed to list models: {}", e));
                }
            },
            Command::Use(model_name) => {
                let valid = match webui::list_models(
                    &config.webui_host,
                    config.webui_port,
                    &config.webui_api_key,
                ) {
                    Ok(models) => models
                        .iter()
                        .any(|m| m.to_lowercase() == model_name.to_lowercase()),
                    Err(_) => false,
                };
                if valid {
                    println!("Model for '{}' set to '{}'", context_name, model_name);
                    self.group_models.set(&key, &model_name);
                    say(
                        rpc,
                        thread,
                        &format!("Model switched to *{}* for this group.", model_name),
                    );
                } else {
                    say(
                        rpc,
                        thread,
                        &format!(
                            "Unknown model '{}'. Use *@bot models* to see available models.",
                            model_name
                        ),
                    );
                }
            }
            Command::Summarize => {
                let model = self
                    .group_models
                    .get(&key)
                    .unwrap_or(config.model.as_str())
                    .to_string();
                if let Some(stored) = self.pending.remove(&key) {
                    println!("Triggered summarization for '{}'", context_name);
                    summarize_and_send(
                        config,
                        rpc,
                        thread,
                        &context_name,
                        &stored,
                        &model,
                        &config.summary_prompt,
                        &self.archive,
                    );
                } else {
                    say(rpc, thread, "No messages to summarize yet.");
                }
            }
            Command::Search(query) => {
                let model = self
                    .group_models
                    .get(&key)
                    .unwrap_or(config.model.as_str())
                    .to_string();
                println!("Search requested in '{}': {}", context_name, query);
                handle_search(config, rpc, thread, &query, &model);
            }
            Command::Imagine(prompt) => {
                if IMAGE_BUSY.swap(true, Ordering::SeqCst) {
                    say(
                        rpc,
                        thread,
                        "Another image is still being generated. Try again in a moment.",
                    );
                    return;
                }
                println!("Image gen requested in '{}': {}", context_name, prompt);
                say(rpc, thread, &format!("Generating image: _{}_...", prompt));
                let cfg = config.clone();
                let tx = self.worker_tx.clone();
                let to = thread.clone();
                thread::spawn(move || {
                    let replies = generate_image_replies(&cfg, &prompt);
                    let _ = tx.send((to, replies));
                    IMAGE_BUSY.store(false, Ordering::SeqCst);
                });
            }
            Command::FactCheck { claim, ref quote } => {
                let model = self
                    .group_models
                    .get(&key)
                    .unwrap_or(config.model.as_str())
                    .to_string();
                let chain = build_reply_chain(quote, &self.archive, 50);
                println!(
                    "Fact-check requested in '{}' (chain: {} msgs): {}",
                    context_name,
                    chain.len(),
                    claim
                );
                handle_fact_check(config, rpc, thread, &chain, &model);
            }
            Command::FactCheckUsage => {
                say(
                    rpc,
                    thread,
                    "To fact-check, *reply* to the message you want to check and tag me with exactly: *@bot is this true?*",
                );
            }
            Command::Stay => self.start_stay(thread, &key, &context_name),
            Command::Shut => {
                if self.sessions.is_stay_active(&key) {
                    self.sessions.end_stay(
                        &key,
                        &config.webui_host,
                        config.webui_port,
                        &config.webui_api_key,
                    );
                    self.stay_pending.remove(&key);
                    println!("Stay mode deactivated in '{}'", context_name);
                    say(rpc, thread, "Session ended. All conversation memory wiped.");
                } else {
                    say(rpc, thread, "I'm not in stay mode. Use *@bot stay* first.");
                }
            }
            Command::Unknown => {
                say(
                    rpc,
                    thread,
                    "Unknown command. Tag me with *help* to see available commands.",
                );
            }
        }
        signal::typing(&mut self.rpc, thread, true);
    }

    fn start_stay(&mut self, thread: &Thread, key: &str, context_name: &str) {
        let config = &self.config;
        if self.sessions.is_stay_active(key) {
            say(
                &mut self.rpc,
                thread,
                "I'm already here. Use *@bot shut* to make me leave.",
            );
            return;
        }
        let model = self.model_for(key);
        if self
            .sessions
            .start_stay(
                key,
                &model,
                &config.webui_host,
                config.webui_port,
                &config.webui_api_key,
            )
            .is_none()
        {
            say(&mut self.rpc, thread, "Failed to start stay session.");
            return;
        }
        // Seed with the most recent messages from the archive, oldest first.
        let mut recent: Vec<&Message> = self
            .archive
            .values()
            .filter(|m| m.group_id.as_deref() == Some(key))
            .collect();
        recent.sort_by_key(|m| m.timestamp);
        let skip = recent.len().saturating_sub(100);
        let recent: String = recent[skip..]
            .iter()
            .map(|m| speaker_line(m))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(session) = self.sessions.stay_sessions.get_mut(key) {
            if !recent.is_empty() {
                session.messages.push(memory::ChatMessage {
                    role: "user".to_string(),
                    content: format!(
                        "Here is the recent conversation history for context:\n{}",
                        recent
                    ),
                });
                session.messages.push(memory::ChatMessage {
                    role: "assistant".to_string(),
                    content: "Got it, I've reviewed the conversation. I'll listen and only speak when I can genuinely help.".to_string(),
                });
            }
        }
        println!("Stay mode activated in '{}'", context_name);
        say(
            &mut self.rpc,
            thread,
            "I'm listening. I'll chime in when I have something useful to add. Use *@bot shut* to dismiss me.",
        );
    }

    /// DM conversation backed by an Open WebUI chat session.
    fn dm_chat(&mut self, thread: &Thread, sender: &str, text: &str) {
        println!("DM from '{}': {}", sender, text);
        let config = &self.config;
        let model = self
            .group_models
            .get(sender)
            .unwrap_or(config.model.as_str())
            .to_string();
        let reply = if let Some(session) = self.sessions.get_or_create_dm(
            sender,
            &model,
            &config.webui_host,
            config.webui_port,
            &config.webui_api_key,
        ) {
            memory::chat_in_session(
                session,
                text,
                &config.dm_prompt,
                &config.webui_host,
                config.webui_port,
                &config.webui_api_key,
            )
        } else {
            // Fallback to stateless chat if session creation fails
            webui::chat(
                &config.webui_host,
                config.webui_port,
                &config.webui_api_key,
                &model,
                &config.dm_prompt,
                text,
            )
        };
        match reply {
            Ok(response) => {
                say(&mut self.rpc, thread, &response);
            }
            Err(e) => {
                eprintln!("DM chat failed for '{}': {}", sender, e);
                say(
                    &mut self.rpc,
                    thread,
                    &format!("Sorry, I couldn't process that: {}", e),
                );
            }
        }
        signal::typing(&mut self.rpc, thread, true);
    }

    /// Periodic work, run after every event and on every idle tick.
    fn tick(&mut self) {
        while let Ok((thread, replies)) = self.worker_rx.try_recv() {
            for out in replies {
                match out {
                    Outgoing::Text(text) => {
                        say(&mut self.rpc, &thread, &text);
                    }
                    Outgoing::Image { caption, png } => {
                        match signal::send_image(&mut self.rpc, &thread, &caption, &png) {
                            Ok(()) => println!("Image sent"),
                            Err(e) => eprintln!("Failed to send image: {}", e),
                        }
                    }
                }
            }
        }

        self.tick_stay();

        let refresh = Duration::from_secs(self.config.group_refresh_interval);
        self.refresh_groups(refresh);

        if scheduler::now_timestamp() >= self.next_scheduled {
            self.scheduled_summaries();
        }
    }

    fn tick_stay(&mut self) {
        let config = &self.config;
        // Auto-shutdown idle stay sessions (3 min timeout)
        let expired = self.sessions.expire_idle_stays(
            &config.webui_host,
            config.webui_port,
            &config.webui_api_key,
        );
        for id in &expired {
            self.stay_pending.remove(id);
            println!(
                "Stay mode auto-expired in '{}' (idle timeout)",
                self.group_name(id)
            );
            say(
                &mut self.rpc,
                &Thread::Group(id.clone()),
                "_Session ended (idle timeout). All conversation memory wiped._",
            );
        }

        let ready: Vec<String> = self
            .stay_pending
            .iter()
            .filter(|(_, (_, last))| last.elapsed() >= STAY_DEBOUNCE)
            .map(|(id, _)| id.clone())
            .collect();
        for group_id in ready {
            let Some((lines, _)) = self.stay_pending.remove(&group_id) else {
                continue;
            };
            self.sessions.touch_stay(&group_id);
            let config = &self.config;
            let Some(session) = self.sessions.stay_sessions.get_mut(&group_id) else {
                continue;
            };
            match memory::should_respond(
                session,
                &lines.join("\n"),
                &config.webui_host,
                config.webui_port,
                &config.webui_api_key,
            ) {
                Ok(Some(response)) => {
                    say(&mut self.rpc, &Thread::Group(group_id), &response);
                }
                Ok(None) => {}
                Err(e) => eprintln!("Stay mode error: {}", e),
            }
        }
    }

    fn scheduled_summaries(&mut self) {
        println!("--- Scheduled summarization ---");
        let ids: Vec<String> = self.pending.keys().cloned().collect();
        for id in ids {
            let Some(stored) = self.pending.remove(&id) else {
                continue;
            };
            let name = self.group_name(&id);
            let model = self.model_for(&id);
            summarize_and_send(
                &self.config,
                &mut self.rpc,
                &Thread::Group(id),
                &name,
                &stored,
                &model,
                &self.config.scheduled_summary_prompt,
                &self.archive,
            );
        }
        self.next_scheduled = scheduler::next_run_timestamp(self.config.schedule);
        println!("Next scheduled run at UNIX {}", self.next_scheduled);
    }
}

/// The account's UUID from `listAccounts`, where the daemon offers it.
fn account_uuid(rpc: &mut Rpc, phone: &str) -> Option<String> {
    let accounts = rpc.call("listAccounts", "").ok()?;
    accounts
        .as_array()
        .iter()
        .find(|a| a.get("number").as_str() == Some(phone))
        .and_then(|a| a.first_str(&["uuid", "aci"]))
}

/// Send, logging failures. Returns whether the send succeeded.
fn say(rpc: &mut Rpc, thread: &Thread, text: &str) -> bool {
    match signal::send(rpc, thread, text) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("Failed to send to {:?}: {}", thread, e);
            false
        }
    }
}

/// "Name: text", preferring the display name.
fn speaker_line(msg: &Message) -> String {
    let name = msg.sender_name.as_deref().unwrap_or(msg.sender.as_str());
    format!("{}: {}", name, msg.text)
}

fn help_text(is_dm: bool, current_model: &str) -> String {
    let prefix = if is_dm { "" } else { "@bot " };
    let fact_check_line = if is_dm {
        ""
    } else {
        "*Reply + @bot is this true?* — Fact-check a message\n"
    };
    let dm_note = if is_dm {
        "\n_In DMs, just type the command directly. Or send any message to chat._"
    } else {
        ""
    };
    format!(
        "**Available commands:**\n\n\
         *{p}summarize* — Summarize messages\n\
         *{p}search <query>* — Search the web\n\
         *{p}imagine <prompt>* — Generate an image\n\
         *{p}models* — List available LLMs\n\
         *{p}use <model>* — Switch LLM\n\
         *{p}stay* — Join the conversation and listen\n\
         *{p}shut* — Leave and wipe session memory\n\
         {fc}\
         *{p}help* — Show this help message\n\n\
         _Current model: {m}_{n}",
        p = prefix,
        fc = fact_check_line,
        m = current_model,
        n = dm_note
    )
}

enum Command {
    Summarize,
    Search(String),
    Imagine(String),
    FactCheck { claim: String, quote: signal::Quote },
    FactCheckUsage,
    Models,
    Use(String),
    Stay,
    Shut,
    Help,
    Unknown,
}

fn is_fact_check_phrase(s: &str) -> bool {
    s == "is this true?" || s == "is this true"
}

/// Extract a command from a message that mentions the bot.
fn extract_command(text: &str, quote: &Option<signal::Quote>) -> Command {
    let cleaned: String = text
        .chars()
        .filter(|c| *c != '\u{FFFC}')
        .collect::<String>();
    let cleaned = cleaned.trim();
    let lower = cleaned.to_lowercase();

    // Fact-check: requires both a reply AND a trigger phrase
    if is_fact_check_phrase(&lower) {
        return match quote {
            Some(q) => Command::FactCheck {
                claim: q.text.clone(),
                quote: q.clone(),
            },
            None => Command::FactCheckUsage,
        };
    }

    if lower.starts_with("summarize") || lower.starts_with("summary") {
        Command::Summarize
    } else if lower.starts_with("help") {
        Command::Help
    } else if lower.starts_with("models")
        || lower.starts_with("list-models")
        || lower.starts_with("list models")
    {
        Command::Models
    } else if lower == "stay" || lower == "join" {
        Command::Stay
    } else if lower == "shut" || lower == "leave" || lower == "stop" {
        Command::Shut
    } else if let Some(model) = strip_command_prefix(&lower, cleaned, "use") {
        Command::Use(model)
    } else if let Some(query) = strip_command_prefix(&lower, cleaned, "search") {
        Command::Search(query)
    } else if let Some(prompt) = strip_command_prefix(&lower, cleaned, "imagine") {
        Command::Imagine(prompt)
    } else {
        Command::Unknown
    }
}

/// Build a reply chain by following quote.id backwards through the archive.
/// Returns messages in chronological order (oldest first), up to max_depth.
fn build_reply_chain(
    start_quote: &signal::Quote,
    archive: &HashMap<i64, signal::Message>,
    max_depth: usize,
) -> Vec<String> {
    let mut chain = Vec::new();

    // Start: try to get the quoted message from archive (has full sender info)
    // If not in archive, fall back to the quote's embedded text
    let mut current_id = start_quote.id;
    if current_id != 0 {
        if let Some(msg) = archive.get(&current_id) {
            let name = msg.sender_name.as_deref().unwrap_or(msg.sender.as_str());
            chain.push(format!("{}: {}", name, msg.text));
            current_id = msg.quote.as_ref().map(|q| q.id).unwrap_or(0);
        } else {
            // Not in archive — use quote's embedded data
            chain.push(format!("{}: {}", start_quote.author, start_quote.text));
            current_id = 0;
        }
    } else {
        chain.push(format!("{}: {}", start_quote.author, start_quote.text));
    }

    // Follow the chain backwards through the archive
    for _ in 0..max_depth {
        if current_id == 0 {
            break;
        }
        if let Some(parent_msg) = archive.get(&current_id) {
            let name = parent_msg
                .sender_name
                .as_deref()
                .unwrap_or(parent_msg.sender.as_str());
            chain.push(format!("{}: {}", name, parent_msg.text));
            current_id = parent_msg.quote.as_ref().map(|q| q.id).unwrap_or(0);
        } else {
            break;
        }
    }

    // Reverse so oldest message is first
    chain.reverse();
    chain
}

/// Strip a command prefix and return the argument, preserving original case.
fn strip_command_prefix(lower: &str, original: &str, prefix: &str) -> Option<String> {
    if lower.starts_with(prefix) {
        let rest = original[prefix.len()..].trim().to_string();
        if rest.is_empty() {
            None
        } else {
            Some(rest)
        }
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn summarize_and_send(
    config: &config::Config,
    rpc: &mut Rpc,
    thread: &Thread,
    group_name: &str,
    messages: &[signal::Message],
    model: &str,
    system_prompt: &str,
    archive: &HashMap<i64, signal::Message>,
) {
    if messages.is_empty() {
        return;
    }

    println!(
        "Summarizing {} message(s) in '{}' with model '{}'",
        messages.len(),
        group_name,
        model
    );
    let transcript = format_transcript(messages, archive);
    let user_prompt = format!(
        "Summarize these messages from the group \"{}\":\n\n{}",
        group_name, transcript
    );

    let summary = match webui::chat(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        model,
        system_prompt,
        &user_prompt,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Summarization failed for '{}': {}", group_name, e);
            return;
        }
    };

    println!("Summary for '{}':\n{}", group_name, summary);

    let formatted = format!(
        "**Chat Summary**\n\n{}\n\n_({} messages summarized)_",
        summary,
        messages.len()
    );

    if say(rpc, thread, &formatted) {
        println!("Summary sent to '{}'", group_name);
    }
}

fn handle_search(
    config: &config::Config,
    rpc: &mut Rpc,
    thread: &Thread,
    query: &str,
    model: &str,
) {
    // First, get search results
    let results = match webui::web_search(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        query,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Search failed: {}", e);
            say(rpc, thread, &format!("Search failed: {}", e));
            return;
        }
    };

    // Summarize the results using the LLM
    let prompt = format!(
        "Based on these web search results for \"{}\", provide a concise answer:\n\n{}",
        query, results
    );

    let answer = match webui::chat(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        model,
        &config.search_prompt,
        &prompt,
    ) {
        Ok(a) => a,
        Err(e) => {
            // Fall back to raw results if LLM fails
            eprintln!("LLM summarization of search results failed: {}", e);
            results.chars().take(1500).collect()
        }
    };

    let message = format!("**Search: {}**\n\n{}", query, answer);

    say(rpc, thread, &message);
}

/// Runs on a worker thread: everything here is HTTP to Open WebUI, and the
/// replies go back to the event loop, which owns the signal-cli connection.
fn generate_image_replies(config: &config::Config, prompt: &str) -> Vec<Outgoing> {
    let image_url = match webui::generate_image(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        prompt,
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("Image generation failed: {}", e);
            return vec![Outgoing::Text(format!("Image generation failed: {}", e))];
        }
    };
    println!("Image generated, downloading from: {}", image_url);
    match webui::download_image(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        &image_url,
    ) {
        Ok(png) => vec![Outgoing::Image {
            caption: prompt.to_string(),
            png,
        }],
        Err(e) => {
            eprintln!("Image download failed: {}", e);
            vec![Outgoing::Text(format!(
                "Generated but failed to download image: {}",
                e
            ))]
        }
    }
}

fn handle_fact_check(
    config: &config::Config,
    rpc: &mut Rpc,
    thread: &Thread,
    chain: &[String],
    model: &str,
) {
    // Build the full thread as context
    let thread_text = chain.join("\n");

    // Step 1: Search the web using the entire thread as the query
    // Strip "Name: " prefixes to get just the content for searching
    let search_query: String = chain
        .iter()
        .filter_map(|line| line.split_once(": ").map(|(_, text)| text))
        .collect::<Vec<_>>()
        .join(" ");
    let search_query: String = search_query.chars().take(500).collect();
    let search_context = match webui::web_search(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        &search_query,
    ) {
        Ok(results) => results,
        Err(e) => {
            eprintln!("Fact-check search failed: {}", e);
            String::new()
        }
    };

    // Step 2: Ask the LLM to fact-check the entire thread
    let prompt = if search_context.is_empty() {
        format!(
            "Fact-check this conversation. Go through each message and check every \
             verifiable claim. Skip pure opinions or reactions that can't be checked.\n\n\
             **Conversation:**\n{}\n\n\
             For each checkable claim, give:\n\
             - The claim (short quote)\n\
             - Verdict: TRUE / FALSE / PARTIALLY TRUE / UNVERIFIABLE\n\
             - One sentence of reasoning\n\n\
             Be concise. No preamble.",
            thread_text
        )
    } else {
        format!(
            "Fact-check this conversation using the search results below. \
             Go through each message and check every verifiable claim. \
             Skip pure opinions or reactions that can't be checked.\n\n\
             **Conversation:**\n{}\n\n\
             **Search Results:**\n{}\n\n\
             For each checkable claim, give:\n\
             - The claim (short quote)\n\
             - Verdict: TRUE / FALSE / PARTIALLY TRUE / UNVERIFIABLE\n\
             - One sentence of reasoning, with source if available\n\n\
             Be concise. No preamble.",
            thread_text, search_context
        )
    };

    let analysis = match webui::chat(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        model,
        &config.fact_check_prompt,
        &prompt,
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Fact-check LLM failed: {}", e);
            say(rpc, thread, &format!("Fact-check failed: {}", e));
            return;
        }
    };

    let message = format!(
        "**Fact Check** _({} messages in thread)_\n\n{}",
        chain.len(),
        analysis
    );

    say(rpc, thread, &message);
}

fn format_transcript(
    messages: &[signal::Message],
    archive: &HashMap<i64, signal::Message>,
) -> String {
    let mut lines = Vec::with_capacity(messages.len());
    for msg in messages {
        let time = scheduler::format_timestamp(msg.timestamp);
        let name = msg.sender_name.as_deref().unwrap_or(msg.sender.as_str());

        // If this message is a reply, show what it's replying to
        if let Some(quote) = &msg.quote {
            // Try to get the quoted author's display name from archive
            let quoted_name = if quote.id != 0 {
                archive
                    .get(&quote.id)
                    .and_then(|m| m.sender_name.as_deref())
                    .unwrap_or(quote.author.as_str())
            } else {
                quote.author.as_str()
            };
            let short_quote: String = quote.text.chars().take(80).collect();
            let ellipsis = if quote.text.len() > 80 { "..." } else { "" };
            lines.push(format!(
                "[{}] {} (replying to {}: \"{}{}\"): {}",
                time, name, quoted_name, short_quote, ellipsis, msg.text
            ));
        } else {
            lines.push(format!("[{}] {}: {}", time, name, msg.text));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_msg(sender: &str, text: &str, ts: i64) -> signal::Message {
        signal::Message {
            sender: sender.to_string(),
            sender_name: Some(sender.to_string()),
            text: text.to_string(),
            timestamp: ts,
            group_id: Some("group.test".to_string()),
            mentions_bot: false,
            quote: None,
        }
    }

    fn make_reply(
        sender: &str,
        text: &str,
        ts: i64,
        quote_id: i64,
        quote_author: &str,
        quote_text: &str,
    ) -> signal::Message {
        signal::Message {
            sender: sender.to_string(),
            sender_name: Some(sender.to_string()),
            text: text.to_string(),
            timestamp: ts,
            group_id: Some("group.test".to_string()),
            mentions_bot: false,
            quote: Some(signal::Quote {
                id: quote_id,
                text: quote_text.to_string(),
                author: quote_author.to_string(),
            }),
        }
    }

    // ── extract_command tests ──

    #[test]
    fn test_cmd_help() {
        assert!(matches!(extract_command("help", &None), Command::Help));
        assert!(matches!(extract_command("  help  ", &None), Command::Help));
    }

    #[test]
    fn test_cmd_summarize() {
        assert!(matches!(
            extract_command("summarize", &None),
            Command::Summarize
        ));
        assert!(matches!(
            extract_command("summary", &None),
            Command::Summarize
        ));
    }

    #[test]
    fn test_cmd_search() {
        match extract_command("search rust programming", &None) {
            Command::Search(q) => assert_eq!(q, "rust programming"),
            _ => panic!("expected Search"),
        }
    }

    #[test]
    fn test_cmd_search_no_query_is_unknown() {
        assert!(matches!(extract_command("search", &None), Command::Unknown));
    }

    #[test]
    fn test_cmd_imagine() {
        match extract_command("imagine a sunset over mountains", &None) {
            Command::Imagine(p) => assert_eq!(p, "a sunset over mountains"),
            _ => panic!("expected Imagine"),
        }
    }

    #[test]
    fn test_cmd_models() {
        assert!(matches!(extract_command("models", &None), Command::Models));
        assert!(matches!(
            extract_command("list-models", &None),
            Command::Models
        ));
        assert!(matches!(
            extract_command("list models", &None),
            Command::Models
        ));
    }

    #[test]
    fn test_cmd_use() {
        match extract_command("use llama3:8b", &None) {
            Command::Use(m) => assert_eq!(m, "llama3:8b"),
            _ => panic!("expected Use"),
        }
    }

    #[test]
    fn test_cmd_unknown() {
        assert!(matches!(
            extract_command("blah blah", &None),
            Command::Unknown
        ));
    }

    #[test]
    fn test_cmd_strips_mention_placeholder() {
        assert!(matches!(
            extract_command("\u{FFFC} help", &None),
            Command::Help
        ));
        assert!(matches!(
            extract_command("\u{FFFC}  summarize", &None),
            Command::Summarize
        ));
    }

    #[test]
    fn test_cmd_fact_check_with_reply() {
        let quote = Some(signal::Quote {
            id: 100,
            text: "The earth is flat".to_string(),
            author: "+123".to_string(),
        });
        match extract_command("is this true?", &quote) {
            Command::FactCheck { claim, .. } => assert_eq!(claim, "The earth is flat"),
            _ => panic!("expected FactCheck"),
        }
    }

    #[test]
    fn test_cmd_fact_check_without_reply_shows_usage() {
        assert!(matches!(
            extract_command("is this true?", &None),
            Command::FactCheckUsage
        ));
    }

    #[test]
    fn test_cmd_fact_check_only_exact_phrase() {
        // "true" alone should NOT trigger fact-check
        let quote = Some(signal::Quote {
            id: 100,
            text: "Some claim".to_string(),
            author: "+123".to_string(),
        });
        // "that's true" should NOT trigger — only "is this true"
        assert!(matches!(
            extract_command("that's true", &quote),
            Command::Unknown
        ));
    }

    #[test]
    fn test_cmd_reply_with_other_command_not_fact_check() {
        let quote = Some(signal::Quote {
            id: 100,
            text: "Some message".to_string(),
            author: "+123".to_string(),
        });
        // Other commands should still work even when replying
        assert!(matches!(extract_command("help", &quote), Command::Help));
        assert!(matches!(
            extract_command("summarize", &quote),
            Command::Summarize
        ));
    }

    // ── build_reply_chain tests ──

    #[test]
    fn test_reply_chain_single_message() {
        let archive: HashMap<i64, signal::Message> = HashMap::new();
        let quote = signal::Quote {
            id: 0,
            text: "Original claim".to_string(),
            author: "Alice".to_string(),
        };

        let chain = build_reply_chain(&quote, &archive, 50);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], "Alice: Original claim");
    }

    #[test]
    fn test_reply_chain_two_deep() {
        let mut archive: HashMap<i64, signal::Message> = HashMap::new();

        // Alice sends "First message" at ts=1000
        archive.insert(1000, make_msg("Alice", "First message", 1000));

        // Bob replies to Alice. Signal quote = {id: 1000, author: "Alice", text: "First message"}
        let quote = signal::Quote {
            id: 1000,
            text: "First message".to_string(),
            author: "Alice".to_string(),
        };

        let chain = build_reply_chain(&quote, &archive, 50);
        // Only 1 entry — the quoted message from archive (no parent beyond it)
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], "Alice: First message");
    }

    #[test]
    fn test_reply_chain_three_deep() {
        let mut archive: HashMap<i64, signal::Message> = HashMap::new();

        // Alice: "Root message" at ts=1000
        archive.insert(1000, make_msg("Alice", "Root message", 1000));

        // Bob replies to Alice at ts=2000
        archive.insert(
            2000,
            make_reply("Bob", "Reply to Alice", 2000, 1000, "Alice", "Root message"),
        );

        // Charlie replies to Bob. Signal quote = {id: 2000, author: "Bob", text: "Reply to Alice"}
        let quote = signal::Quote {
            id: 2000,
            text: "Reply to Alice".to_string(),
            author: "Bob".to_string(),
        };

        let chain = build_reply_chain(&quote, &archive, 50);
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0], "Alice: Root message"); // followed from Bob's quote
        assert_eq!(chain[1], "Bob: Reply to Alice"); // the quoted message itself
    }

    #[test]
    fn test_reply_chain_respects_max_depth() {
        let mut archive: HashMap<i64, signal::Message> = HashMap::new();

        // Build a chain of 10 messages
        archive.insert(1000, make_msg("User", "Msg 1", 1000));
        for i in 1..10 {
            let ts = 1000 + i * 1000;
            let prev_ts = ts - 1000;
            archive.insert(
                ts,
                make_reply(
                    "User",
                    &format!("Msg {}", i + 1),
                    ts,
                    prev_ts,
                    "User",
                    &format!("Msg {}", i),
                ),
            );
        }

        let quote = signal::Quote {
            id: 10000,
            text: "Msg 11".to_string(),
            author: "User".to_string(),
        };

        // Limit to 3
        let chain = build_reply_chain(&quote, &archive, 3);
        assert!(chain.len() <= 4); // quote itself + max 3 parents
    }

    #[test]
    fn test_reply_chain_missing_parent_stops() {
        let archive: HashMap<i64, signal::Message> = HashMap::new();

        // Quote references a message not in archive
        let quote = signal::Quote {
            id: 99999,
            text: "Reply to unknown".to_string(),
            author: "Bob".to_string(),
        };

        let chain = build_reply_chain(&quote, &archive, 50);
        // Should still have the quote itself
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], "Bob: Reply to unknown");
    }

    // ── format_transcript tests ──

    #[test]
    fn test_transcript_basic() {
        let archive: HashMap<i64, signal::Message> = HashMap::new();
        let msgs = vec![
            make_msg("Alice", "Hello", 1710513000000),
            make_msg("Bob", "Hi there", 1710513060000),
        ];

        let transcript = format_transcript(&msgs, &archive);
        assert!(transcript.contains("Alice: Hello"));
        assert!(transcript.contains("Bob: Hi there"));
    }

    #[test]
    fn test_transcript_with_reply_context() {
        let mut archive: HashMap<i64, signal::Message> = HashMap::new();
        let original = make_msg("Alice", "I think Rust is great", 1000);
        archive.insert(1000, original);

        let reply = make_reply(
            "Bob",
            "Totally agree",
            2000,
            1000,
            "Alice",
            "I think Rust is great",
        );
        let msgs = vec![reply];

        let transcript = format_transcript(&msgs, &archive);
        assert!(transcript.contains("replying to Alice"));
        assert!(transcript.contains("I think Rust is great"));
        assert!(transcript.contains("Totally agree"));
    }

    #[test]
    fn test_transcript_reply_truncates_long_quotes() {
        let archive: HashMap<i64, signal::Message> = HashMap::new();
        let long_text = "a".repeat(200);
        let reply = make_reply("Bob", "Short reply", 2000, 1000, "Alice", &long_text);
        let msgs = vec![reply];

        let transcript = format_transcript(&msgs, &archive);
        assert!(transcript.contains("..."));
        // Should be truncated to 80 chars
        assert!(!transcript.contains(&"a".repeat(200)));
    }

    #[test]
    fn test_transcript_reply_resolves_display_name_from_archive() {
        let mut archive: HashMap<i64, signal::Message> = HashMap::new();
        let mut original = make_msg("uuid-1234", "Original", 1000);
        original.sender_name = Some("Alice".to_string());
        archive.insert(1000, original);

        // Reply where author is a UUID, but archive has display name
        let reply = make_reply("Bob", "Reply", 2000, 1000, "uuid-1234", "Original");
        let msgs = vec![reply];

        let transcript = format_transcript(&msgs, &archive);
        assert!(transcript.contains("replying to Alice"));
        assert!(!transcript.contains("uuid-1234"));
    }

    // ── is_fact_check_phrase tests ──

    #[test]
    fn test_fact_check_exact_phrase() {
        assert!(is_fact_check_phrase("is this true?"));
        assert!(is_fact_check_phrase("is this true"));
    }

    #[test]
    fn test_fact_check_rejects_similar_phrases() {
        assert!(!is_fact_check_phrase("is that true"));
        assert!(!is_fact_check_phrase("true"));
        assert!(!is_fact_check_phrase("is this really true"));
        assert!(!is_fact_check_phrase("fact check"));
        assert!(!is_fact_check_phrase(""));
    }

    // ── webui search result formatting ──

    #[test]
    fn test_search_results_formatting() {
        let body = r#"{"status":true,"collection_names":["web-search"],"items":[{"link":"https://example.com","title":"Example Title","snippet":"This is a snippet of text"},{"link":"https://other.com","title":"Other Result","snippet":"Another snippet"}]}"#;

        let result = webui::format_search_results_for_test(body);
        assert!(result.contains("Example Title"));
        assert!(result.contains("https://example.com"));
        assert!(result.contains("This is a snippet"));
        assert!(result.contains("Other Result"));
    }

    // ── DM command parsing (no @mention needed) ──

    #[test]
    fn test_dm_help_no_mention_needed() {
        // In DMs, commands work without the U+FFFC mention placeholder
        assert!(matches!(extract_command("help", &None), Command::Help));
        assert!(matches!(extract_command("models", &None), Command::Models));
    }

    #[test]
    fn test_dm_search() {
        match extract_command("search weather today", &None) {
            Command::Search(q) => assert_eq!(q, "weather today"),
            _ => panic!("expected Search"),
        }
    }

    #[test]
    fn test_dm_imagine() {
        match extract_command("imagine a cat in space", &None) {
            Command::Imagine(p) => assert_eq!(p, "a cat in space"),
            _ => panic!("expected Imagine"),
        }
    }

    #[test]
    fn test_dm_use_model() {
        match extract_command("use qwen3:14b", &None) {
            Command::Use(m) => assert_eq!(m, "qwen3:14b"),
            _ => panic!("expected Use"),
        }
    }

    #[test]
    fn test_dm_freeform_text_is_unknown() {
        // Regular chat messages should be Unknown (routed to LLM chat in DMs)
        assert!(matches!(
            extract_command("what is the meaning of life", &None),
            Command::Unknown
        ));
        assert!(matches!(
            extract_command("hello there", &None),
            Command::Unknown
        ));
        assert!(matches!(
            extract_command("tell me a joke", &None),
            Command::Unknown
        ));
    }

    #[test]
    fn test_dm_fact_check_usage_without_reply() {
        assert!(matches!(
            extract_command("is this true?", &None),
            Command::FactCheckUsage
        ));
    }

    // ── bot_name prompt substitution ──

    #[test]
    fn test_bot_name_substitution_in_prompt() {
        let prompt = "You are {bot_name}, a helpful assistant.";
        let result = prompt.replace("{bot_name}", "TestBot");
        assert_eq!(result, "You are TestBot, a helpful assistant.");
    }

    #[test]
    fn test_bot_name_substitution_multiple_occurrences() {
        let prompt = "{bot_name} is ready. Ask {bot_name} anything.";
        let result = prompt.replace("{bot_name}", "Crawly");
        assert_eq!(result, "Crawly is ready. Ask Crawly anything.");
    }

    #[test]
    fn test_bot_name_substitution_empty_name_leaves_placeholder() {
        let prompt = "You are {bot_name}, a helper.";
        let result = prompt.replace("{bot_name}", "");
        assert_eq!(result, "You are , a helper.");
    }

    // ── DM vs group message routing ──

    #[test]
    fn test_message_without_group_id_is_dm() {
        let msg = signal::Message {
            sender: "uuid-sender".to_string(),
            sender_name: Some("Alice".to_string()),
            text: "hello".to_string(),
            timestamp: 1000,
            group_id: None,
            mentions_bot: false,
            quote: None,
        };
        assert!(msg.group_id.is_none()); // DM
    }

    #[test]
    fn test_message_with_group_id_is_group() {
        let msg = make_msg("Alice", "hello", 1000);
        assert!(msg.group_id.is_some()); // Group
    }

    pub(super) fn test_config(endpoint: crate::rpc::Endpoint, webui_port: u16) -> config::Config {
        config::Config {
            signal_cli: endpoint,
            bot_uuid: "bot-uuid".to_string(),
            webui_host: "127.0.0.1".to_string(),
            webui_port,
            webui_api_key: "test".to_string(),
            model: "test-model".to_string(),
            signal_phone: "+15550001111".to_string(),
            bot_name: "Crawly".to_string(),
            schedule: config::Schedule::Weekly,
            summary_prompt: "summarize".to_string(),
            group_refresh_interval: 300,
            scheduled_summary_prompt: "scheduled".to_string(),
            dm_prompt: "dm".to_string(),
            search_prompt: "search".to_string(),
            fact_check_prompt: "fact".to_string(),
            dm_allow: vec!["+1222".to_string()],
            read_receipts: true,
            store_path: std::env::temp_dir()
                .join(format!(
                    "crawly-test-{}-{}.enc",
                    webui_port,
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned(),
        }
    }
}

/// End to end over the real transports: a fake signal-cli daemon on a unix
/// socket and a fake Open WebUI on TCP.
#[cfg(test)]
mod plumbing {
    use super::tests::test_config;
    use super::*;
    use crate::json::{self, Value};
    use crate::rpc::Endpoint;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;

    /// Pushes `notifications` once the bot has subscribed, answers every request,
    /// and reports each request it saw.
    fn fake_daemon(tag: &str, notifications: Vec<String>) -> (Endpoint, mpsc::Receiver<Value>) {
        let path = std::env::temp_dir().join(format!("crawly-{}-{}.sock", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut queued = notifications.into_iter();
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                let req = json::parse(&line).unwrap();
                let id = req.get("id").as_i64().unwrap();
                let result = match req.get("method").as_str() {
                    Some("listGroups") => r#"[{"id":"G1=","name":"Friends","isMember":true}]"#,
                    Some("listAccounts") => "[]",
                    _ => r#"{"timestamp":1}"#,
                };
                let subscribed = req.get("method").as_str() == Some("subscribeReceive");
                tx.send(req).unwrap();
                let res = format!(r#"{{"jsonrpc":"2.0","result":{},"id":{}}}"#, result, id);
                if w.write_all(format!("{}\n", res).as_bytes()).is_err() {
                    break;
                }
                if subscribed {
                    for n in queued.by_ref() {
                        w.write_all(format!("{}\n", n).as_bytes()).unwrap();
                    }
                }
            }
        });
        (Endpoint::Unix(path.to_string_lossy().into_owned()), rx)
    }

    /// Answers every chat request with `reply` and reports each request body.
    fn fake_webui(reply: &'static str) -> (u16, mpsc::Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).unwrap();
                if let Ok(v) = json::parse(&String::from_utf8_lossy(&body)) {
                    let _ = tx.send(v);
                }
                let payload = format!(
                    r#"{{"message":{{"role":"assistant","content":"{}"}}}}"#,
                    json::escape(reply)
                );
                let res = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(res.as_bytes());
            }
        });
        (port, rx)
    }

    fn receive(source: &str, name: &str, ts: i64, body: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","method":"receive","params":{{"subscription":0,"result":{{"envelope":{{"source":"{s}","sourceNumber":"{s}","sourceName":"{n}","timestamp":{ts},"dataMessage":{{"timestamp":{ts},{b}}}}}}}}}}}"#,
            s = source,
            n = name,
            ts = ts,
            b = body
        )
    }

    const MENTION: &str =
        r#""mentions":[{"number":"+15550001111","uuid":"bot-uuid","start":0,"length":1}]"#;
    const GROUP: &str = r#""groupInfo":{"groupId":"G1=","type":"DELIVER"}"#;

    fn drain(rx: &mpsc::Receiver<Value>) -> Vec<Value> {
        rx.try_iter().collect()
    }

    fn sends(reqs: &[Value]) -> Vec<&Value> {
        reqs.iter()
            .filter(|r| r.get("method").as_str() == Some("send"))
            .collect()
    }

    #[test]
    fn test_group_mention_help_answers_in_the_group_with_styles() {
        let (endpoint, rpc_rx) = fake_daemon(
            "help",
            vec![receive(
                "+1333",
                "Alice",
                100,
                &format!(r#""message":"￼ help",{},{}"#, MENTION, GROUP),
            )],
        );
        let (port, _) = fake_webui("unused");
        let rpc = Rpc::connect(&endpoint, Duration::from_millis(50)).unwrap();
        let mut bot = Bot::new(test_config(endpoint, port), rpc);
        bot.run_once().unwrap();

        let reqs = drain(&rpc_rx);
        let methods: Vec<&str> = reqs
            .iter()
            .filter_map(|r| r.get("method").as_str())
            .collect();
        assert_eq!(methods[0], "subscribeReceive");
        assert!(methods.contains(&"sendReceipt"));
        let sent = sends(&reqs);
        assert_eq!(sent.len(), 1);
        let p = sent[0].get("params");
        assert_eq!(p.get("groupId").as_str(), Some("G1="));
        let text = p.get("message").as_str().unwrap();
        assert!(
            text.starts_with("Available commands:"),
            "markdown stripped: {}",
            text
        );
        assert!(!p.get("textStyle").as_array().is_empty());
    }

    #[test]
    fn test_dm_from_stranger_produces_no_traffic() {
        let (endpoint, rpc_rx) = fake_daemon(
            "stranger",
            vec![receive("+1999", "Mallory", 200, r#""message":"hello?""#)],
        );
        let (port, webui_rx) = fake_webui("should not be asked");
        let rpc = Rpc::connect(&endpoint, Duration::from_millis(50)).unwrap();
        let mut bot = Bot::new(test_config(endpoint, port), rpc);
        bot.run_once().unwrap();

        let reqs = drain(&rpc_rx);
        assert!(
            reqs.iter().all(|r| matches!(
                r.get("method").as_str(),
                Some("subscribeReceive" | "listGroups")
            )),
            "unexpected calls: {:?}",
            reqs.iter()
                .map(|r| r.get("method").clone())
                .collect::<Vec<_>>()
        );
        assert!(drain(&webui_rx).is_empty());
    }

    #[test]
    fn test_summarize_sends_named_transcript_to_the_model() {
        let (endpoint, rpc_rx) = fake_daemon(
            "summary",
            vec![
                receive(
                    "+1333",
                    "Alice",
                    1000,
                    &format!(r#""message":"lunch at noon?",{}"#, GROUP),
                ),
                receive(
                    "+1444",
                    "Bob",
                    2000,
                    &format!(r#""message":"yes, the usual place",{}"#, GROUP),
                ),
                receive(
                    "+1333",
                    "Alice",
                    3000,
                    &format!(r#""message":"￼ summarize",{},{}"#, MENTION, GROUP),
                ),
            ],
        );
        let (port, webui_rx) = fake_webui("They agreed on lunch.");
        let rpc = Rpc::connect(&endpoint, Duration::from_millis(50)).unwrap();
        let mut bot = Bot::new(test_config(endpoint, port), rpc);
        for _ in 0..3 {
            bot.run_once().unwrap();
        }

        let asked = drain(&webui_rx);
        assert_eq!(asked.len(), 1);
        let user = asked[0].get("messages").as_array()[1]
            .get("content")
            .as_str()
            .unwrap();
        assert!(
            user.contains("Friends"),
            "group name from listGroups: {}",
            user
        );
        assert!(user.contains("Alice: lunch at noon?"));
        assert!(user.contains("Bob: yes, the usual place"));
        assert!(
            !user.contains("summarize"),
            "the command itself is not transcript"
        );

        let reqs = drain(&rpc_rx);
        let sent = sends(&reqs);
        let text = sent
            .last()
            .unwrap()
            .get("params")
            .get("message")
            .as_str()
            .unwrap();
        assert!(text.contains("They agreed on lunch."));
        assert!(text.contains("(2 messages summarized)"));
    }

    #[test]
    fn test_allowed_dm_chats_back_to_the_sender() {
        let (endpoint, rpc_rx) = fake_daemon(
            "dm",
            vec![receive(
                "+1222",
                "Friend",
                300,
                r#""message":"what is 2+2?""#,
            )],
        );
        let (port, _) = fake_webui("4");
        let rpc = Rpc::connect(&endpoint, Duration::from_millis(50)).unwrap();
        let mut bot = Bot::new(test_config(endpoint, port), rpc);
        bot.run_once().unwrap();

        let reqs = drain(&rpc_rx);
        let sent = sends(&reqs);
        assert_eq!(sent.len(), 1);
        let p = sent[0].get("params");
        assert_eq!(p.get("recipient").as_array()[0].as_str(), Some("+1222"));
        assert_eq!(p.get("message").as_str(), Some("4"));
    }
}
