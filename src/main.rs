mod agent;
mod audio;
mod call;
mod cards;
mod config;
mod crypto;
mod http;
mod json;
mod mcp;
mod memory;
mod rpc;
mod scheduler;
mod signal;
mod store;
mod tavern;
mod voice;
mod web;
mod webui;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How long `signal::next_event` blocks before periodic work gets a turn.
const TICK: Duration = Duration::from_secs(1);
/// Most messages handled in one round; a busy burst is split over several.
const MAX_BATCH: usize = 50;
/// Stay mode answers a burst of messages once, after the group goes quiet this long.
const STAY_DEBOUNCE: Duration = Duration::from_secs(4);
/// Received files older than this are deleted even if no message referenced them.
const ATTACHMENT_MAX_AGE: Duration = Duration::from_secs(600);
/// Declined DMs logged per run, enough to debug a setup without filling the journal.
const DECLINED_LOG_LIMIT: u32 = 8;

/// Set while an image worker runs; image generation is one at a time.
static IMAGE_BUSY: AtomicBool = AtomicBool::new(false);

fn main() {
    println!("=== Signal Bot Crawly ===");

    let mut config = match config::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Configuration error: {}", e);
            std::process::exit(1);
        }
    };

    webui::set_connections(&config.connections);

    // ring builds anywhere without cmake; it lacks only post-quantum key exchange
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    webui::set_require_zdr(config.require_zdr);
    if !config.require_zdr {
        eprintln!("Warning: REQUIRE_ZDR=false; LLM requests don't ask for zero data retention");
    }
    let cleaned = webui::delete_legacy_bot_chats(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
    );
    if cleaned > 0 {
        println!(
            "Deleted {} chat(s) older versions left in Open WebUI",
            cleaned
        );
    }
    let images =
        webui::delete_leftover_images(&config.webui_host, config.webui_port, &config.webui_api_key);
    if images > 0 {
        println!(
            "Deleted {} image(s) older versions left in Open WebUI",
            images
        );
    }
    println!("Schedule: {:?}", config.schedule);
    println!("Model: {}", config.model);
    println!("Open WebUI: {}:{}", config.webui_host, config.webui_port);

    agent::init(agent::Settings {
        webui_host: config.webui_host.clone(),
        webui_port: config.webui_port,
        webui_api_key: config.webui_api_key.clone(),
        image_api_url: config.image_api_url.clone(),
        image_api_key: config.image_api_key.clone(),
        image_model: config.image_model.clone(),
        image_models: config.image_models.clone(),
        mcp_config: config.mcp_config.clone(),
        vision_model: config.vision_model.clone(),
        audio_model: config.audio_model.clone(),
        song_api_url: config.song_api_url.clone(),
        song_api_key: config.song_api_key.clone(),
        song_models: config.song_models.clone(),
        attachments_dir: config.attachments_dir.clone(),
        session_key: config.state_key.clone(),
        admins: config.admins.clone(),
    });

    voice::init(config.speech.clone());
    if voice::enabled() {
        println!("Speech: on (voice-message replies)");
    }

    // A missing socket on a cold boot exits here; the service manager restarts us.
    if let Err(e) = signal::connect(&config.signal_cli, TICK) {
        eprintln!("{}", e);
        std::process::exit(1);
    }
    match signal::subscribe() {
        Ok(()) => println!("Subscribed to messages (manual receive mode)"),
        Err(e) => println!("Not subscribing ({}); assuming --receive-mode=on-start", e),
    }

    // Its name is the one on its own Signal profile (people see and tag that); BOT_NAME only
    // when the profile has none
    let name = signal::own_profile_name(&config.signal_phone).unwrap_or(config.bot_name.clone());
    config.set_bot_name(&name);
    println!("Bot name: {}", config.bot_name);

    // The bot's UUID, for mention detection
    if config.bot_uuid.is_empty() {
        config.bot_uuid = signal::account_uuid(&config.signal_phone).unwrap_or_default();
    }
    let bot_uuid = if config.bot_uuid.is_empty() {
        eprintln!("Warning: bot UUID unknown; mentions are matched by number only (set BOT_UUID)");
        config.signal_phone.clone()
    } else {
        config.bot_uuid.clone()
    };
    let own_ids = [config.signal_phone.clone(), config.bot_uuid.clone()];
    let own_ids: Vec<&str> = own_ids.iter().map(String::as_str).collect();
    let _ = BOT_IDENTITY.set((bot_uuid.clone(), config.bot_name.clone()));

    if !std::path::Path::new(&config.attachments_dir).is_dir() {
        eprintln!(
            "Warning: signal-cli's attachment directory isn't reachable (SIGNAL_CLI_ATTACHMENTS); \
             received files can't be deleted after use"
        );
    }
    signal::purge_attachments(&config.attachments_dir, ATTACHMENT_MAX_AGE);

    // Fetch all groups the bot is a member of
    let groups = fetch_groups_with_retry();
    println!("Monitoring {} group(s)", groups.len());

    // Message store: group_id -> accumulated messages
    let mut store: HashMap<String, Vec<signal::Message>> = HashMap::new();
    // Per-group model overrides: encrypted persistent store
    let store_path = config.store_path.clone();
    // Older versions keyed the store with the API key; it is re-encrypted with the state key
    let mut group_models = store::EncryptedStore::open_migrating(
        &store_path,
        &config.state_key,
        &config.webui_api_key,
    );
    println!("State store: {}", store_path);
    // Uploaded character cards and picked personas, next to the state store
    let cards_dir = std::path::Path::new(&store_path)
        .parent()
        .map(|p| p.join("cards"))
        .unwrap_or_else(|| std::path::PathBuf::from("cards"));
    if config.calls {
        call::start(call::Settings {
            endpoint: config.signal_cli.clone(),
            dm_allow: config.dm_allow.clone(),
            model: config.model.clone(),
            call_model: config.call_model.clone(),
            bot_name: config.bot_name.clone(),
            own_id: if config.bot_uuid.is_empty() {
                config.signal_phone.clone()
            } else {
                config.bot_uuid.clone()
            },
            dm_prompt: config.dm_prompt.clone(),
            store_path: store_path.clone(),
            cards_dir: cards_dir.to_string_lossy().into_owned(),
            state_key: config.state_key.clone(),
        });
        // With calls on, the agent can place them too
        agent::refresh_in_background();
    }
    let mut cards = cards::CardStore::open_migrating(
        &cards_dir.to_string_lossy(),
        &config.state_key,
        &config.webui_api_key,
    );
    if config.state_key == config.webui_api_key {
        eprintln!(
            "Warning: BOT_STATE_KEY is not set; settings and character cards are encrypted with the \
             Open WebUI API key. Set BOT_STATE_KEY to a long random secret (it takes over automatically)."
        );
    }
    // Stay mode survives restarts (only the flag; the conversation itself is in memory only)
    let mut sessions = memory::SessionManager::new();
    for g in &groups {
        if group_models.get(&stay_key(&g.id)).is_some() {
            let model = &webui::chat_models(group_models.get(&g.id), &config.model);
            sessions.start_stay(&g.id, model, 0);
            println!("Stay mode restored");
        }
    }
    // Persona conversations per chat (in memory only)
    let mut roleplay: HashMap<String, Vec<memory::ChatMessage>> = HashMap::new();
    // Chats reset with `reset`: messages before this timestamp no longer count as context
    let mut reset_at: HashMap<String, i64> = HashMap::new();
    // Message archive for following reply chains, per chat
    let mut archive = Archive::default();
    // Ephemeral conversation sessions — backed by Open WebUI chats, wiped on restart
    let mut next_scheduled = scheduler::next_run_timestamp(config.schedule);
    let mut groups = groups;
    let mut last_group_refresh: u64 = 0;
    // Caps chat replies per group, so two bots tagging each other can't loop forever
    let mut reply_budget = ReplyBudget::new(3, 60);
    // People seen per group as (display name, uuid), so the bot's "@Name" becomes a real tag
    let mut people: HashMap<String, Vec<(String, String)>> = HashMap::new();
    println!("Next scheduled run at UNIX {}", next_scheduled);

    // When each group last got a message, for the stay-mode debounce
    let mut last_message_at: HashMap<String, Instant> = HashMap::new();
    let mut declined_logged: u32 = 0;
    // Events drained while an answer was being made. They are handled in the next round, never
    // dropped; a newer DM from the same sender supersedes the unsent answer instead of joining
    // a queue of separate replies.
    let mut deferred_messages: Vec<signal::Message> = Vec::new();
    let mut deferred_reactions: Vec<signal::Reaction> = Vec::new();
    let mut deferred_files: Vec<String> = Vec::new();
    let mut dm_unsent: HashMap<String, bool> = HashMap::new();

    // Event loop: one round per batch of pushed messages, or per idle tick
    loop {
        // Refresh group list periodically
        let now = scheduler::now_timestamp();
        if now - last_group_refresh > config.group_refresh_interval {
            if let Ok(new_groups) = signal::list_groups() {
                if !new_groups.is_empty() && new_groups.len() != groups.len() {
                    println!(
                        "Groups updated: {} -> {} group(s)",
                        groups.len(),
                        new_groups.len()
                    );
                    groups = new_groups;
                }
            }
            signal::purge_attachments(&config.attachments_dir, ATTACHMENT_MAX_AGE);
            if last_group_refresh != 0 {
                // New MCP servers, tools and skills from Open WebUI or the local config
                agent::refresh_in_background();
            }
            last_group_refresh = now;
        }

        // Every received file is deleted from signal-cli's storage once this round is handled
        let mut received_files: Vec<String> = std::mem::take(&mut deferred_files);
        // Wait up to a tick for a message, then take whatever else is already queued
        let mut messages: Vec<signal::Message> = std::mem::take(&mut deferred_messages);
        let mut reactions: Vec<signal::Reaction> = std::mem::take(&mut deferred_reactions);
        while messages.len() < MAX_BATCH {
            match signal::next_event() {
                Ok(rpc::Event::Notification(n)) => {
                    if let Some(env) = signal::envelope(&n) {
                        received_files.extend(signal::attachment_ids(env));
                        messages.extend(signal::parse_envelope(env, &own_ids));
                        reactions.extend(signal::parse_reaction(env, &own_ids));
                    }
                }
                Ok(rpc::Event::Idle) => break,
                Err(e) => {
                    // The service manager restarts us; with manual receive mode nothing is lost
                    eprintln!("{}", e);
                    std::process::exit(1);
                }
            }
        }
        if !messages.is_empty() {
            println!("Received {} message(s)", messages.len());
        }

        // Collect commands and store regular messages
        let mut commands: Vec<(String, Command, String)> = Vec::new();
        // DM conversations: sender -> chat message
        let mut dm_chats: Vec<(String, String, signal::Message)> = Vec::new();
        // Group messages that tag the bot but aren't a command: they get a chat reply
        let mut mention_chats: Vec<(String, signal::Message)> = Vec::new();

        // A call's transcript joins the DM conversation, so the chat remembers it
        for (chat, transcript) in call::take_finished() {
            let record = format!(
                "[Transcript of the voice call you just had with them]\n{}",
                transcript
            );
            let is_group = groups.iter().any(|g| g.id == chat);
            if is_group {
                if cards.persona(&chat) != 0 {
                    if let Some(log) = roleplay.get_mut(&chat) {
                        push_user_line(log, &record);
                        log.push(memory::ChatMessage::new("assistant", "(The call ended.)"));
                    }
                } else if let Some(session) = sessions.stay_sessions.get_mut(&chat) {
                    session
                        .messages
                        .push(memory::ChatMessage::new("user", &record));
                    session
                        .messages
                        .push(memory::ChatMessage::new("assistant", "(The call ended.)"));
                    memory::trim_history(&mut session.messages);
                }
                continue;
            }
            if cards.persona(&chat) != 0 {
                let log = roleplay.entry(chat.clone()).or_default();
                push_user_line(log, &record);
                log.push(memory::ChatMessage::new("assistant", "(The call ended.)"));
                call::note_history(&chat, "", log);
            } else {
                let model = &webui::chat_models(group_models.get(&chat), &config.model);
                let session = sessions.get_or_create_dm(&chat, model);
                session
                    .messages
                    .push(memory::ChatMessage::new("user", &record));
                session
                    .messages
                    .push(memory::ChatMessage::new("assistant", "(The call ended.)"));
                memory::trim_history(&mut session.messages);
                call::note_history(&chat, "", &session.messages);
            }
        }

        // What was sent after the answer that promised it (songs), so the chat knows
        for (chat, note) in agent::take_delivered() {
            let note = memory::ChatMessage::new("assistant", &note);
            if cards.persona(&chat) != 0 {
                if let Some(log) = roleplay.get_mut(&chat) {
                    log.push(note);
                    call::note_history(&chat, "", log);
                }
            } else if let Some(session) = sessions.dm_sessions.get_mut(&chat) {
                session.messages.push(note);
                call::note_history(&chat, "", &session.messages);
            } else if let Some(session) = sessions.stay_sessions.get_mut(&chat) {
                session.messages.push(note);
            }
        }

        // The bot's own messages, so reply chains through its answers can be followed
        for (chat, sent) in signal::take_sent() {
            archive.insert(&chat, sent);
        }
        // Reactions become part of the reacted message, as the model sees it
        for r in &reactions {
            if let Some(m) = store
                .get_mut(&r.chat)
                .and_then(|v| v.iter_mut().rfind(|m| m.timestamp == r.target_timestamp))
            {
                signal::apply_reaction(m, r);
            }
            if let Some(m) = archive.get_mut(&r.chat, r.target_timestamp) {
                signal::apply_reaction(m, r);
            }
        }

        for mut msg in messages {
            // Skip bot's own messages
            if msg.sender == config.signal_phone
                || msg.sender_uuid.as_deref() == Some(bot_uuid.as_str())
            {
                continue;
            }
            // Signal often gives only a number for a name: use the name we know them by, or
            // an alias that still works as a tag
            if let Some(g) = msg.group_id.clone() {
                let known = people.entry(g.clone()).or_default();
                learn_people(known, &msg, &bot_uuid);
                name_mentions(known, &mut msg, &bot_uuid);
                call::note_people(&g, known);
            }
            // Archive every message for reply chain lookups
            if !msg.text.is_empty() {
                archive.insert(&chat_of(&msg), msg.clone());
            }
            let user_name = sender_label(&msg).to_string();
            let images: Vec<signal::Attachment> = msg
                .attachments
                .iter()
                .filter(|a| is_card_upload(a))
                .cloned()
                .collect();
            let sounds: Vec<signal::Attachment> = msg
                .attachments
                .iter()
                .filter(|a| is_audio(a))
                .cloned()
                .collect();

            if let Some(group_id) = msg.group_id.clone() {
                last_message_at.insert(group_id.clone(), Instant::now());
                // Group message — require @mention for commands
                if msg.mentions_bot {
                    acknowledge(&config, &msg);
                    let cmd = extract_command(&msg.text, &msg.quote);
                    let has_files = !images.is_empty();
                    // Cards are imported here, before commands, so "persona N" can follow
                    let mut viewed =
                        handle_files(&config, &mut cards, &group_id, &images, true, &msg);
                    viewed.extend(listen(&group_id, &sounds, &msg));
                    if msg.sticker.is_some() {
                        viewed.push(see_sticker(&group_id, &msg));
                    }
                    for note in &viewed {
                        msg.text.push_str("\n\n");
                        msg.text.push_str(note);
                    }
                    match cmd {
                        // A card upload's caption isn't a chat message
                        Command::Unknown if has_files && viewed.is_empty() => {}
                        Command::Unknown => {
                            if cards.persona(&group_id) != 0 {
                                let line =
                                    format!("{}: {}", user_name, text_with_quote(&msg, &archive));
                                push_user_line(
                                    roleplay.entry(group_id.clone()).or_default(),
                                    &line,
                                );
                            }
                            mention_chats.push((group_id, msg));
                        }
                        cmd => commands.push((group_id, cmd, user_name)),
                    }
                    continue;
                }
                // Pictures are part of the conversation: with stay on the bot looks at them,
                // otherwise the context at least shows one was sent
                if !images.is_empty() {
                    let notes = if sessions.is_stay_active(&group_id) {
                        view_pictures(&group_id, &images, &msg)
                    } else {
                        Vec::new()
                    };
                    let notes = if notes.is_empty() {
                        vec!["[sent a picture]".to_string()]
                    } else {
                        notes
                    };
                    for note in notes {
                        if !msg.text.is_empty() {
                            msg.text.push_str("\n\n");
                        }
                        msg.text.push_str(&note);
                    }
                }
                if !sounds.is_empty() {
                    let notes = if sessions.is_stay_active(&group_id) {
                        listen(&group_id, &sounds, &msg)
                    } else {
                        vec!["[sent an audio clip]".to_string()]
                    };
                    for note in notes {
                        if !msg.text.is_empty() {
                            msg.text.push_str("\n\n");
                        }
                        msg.text.push_str(&note);
                    }
                }
                if msg.sticker.is_some() {
                    let note = if sessions.is_stay_active(&group_id) {
                        see_sticker(&group_id, &msg)
                    } else {
                        "[sent a sticker]".to_string()
                    };
                    if !msg.text.is_empty() {
                        msg.text.push_str("\n\n");
                    }
                    msg.text.push_str(&note);
                }
                if msg.text.is_empty() {
                    continue;
                }
                if cards.persona(&group_id) != 0 {
                    let line = format!("{}: {}", user_name, display_text(&msg));
                    push_user_line(roleplay.entry(group_id.clone()).or_default(), &line);
                }
                store.entry(group_id).or_default().push(msg);
            } else {
                // Direct message — no @mention needed
                let sender = msg.sender.clone();
                if !dm_allowed(&config, &msg) {
                    if declined_logged < DECLINED_LOG_LIMIT {
                        declined_logged += 1;
                        eprintln!("No reply: a DM from someone not in DM_ALLOW");
                    }
                    continue;
                }
                acknowledge(&config, &msg);
                agent::note_dm_sender(&sender, msg.sender_uuid.as_deref());
                if !images.is_empty() {
                    let viewed = handle_files(&config, &mut cards, &sender, &images, false, &msg);
                    // The caption of a card upload only counts if it's a command
                    if viewed.is_empty()
                        && matches!(extract_command(&msg.text, &msg.quote), Command::Unknown)
                    {
                        continue;
                    }
                    for note in &viewed {
                        msg.text.push_str("\n\n");
                        msg.text.push_str(note);
                    }
                }
                for note in listen(&sender, &sounds, &msg) {
                    if !msg.text.is_empty() {
                        msg.text.push_str("\n\n");
                    }
                    msg.text.push_str(&note);
                }
                if msg.sticker.is_some() {
                    let note = see_sticker(&sender, &msg);
                    if !msg.text.is_empty() {
                        msg.text.push_str("\n\n");
                    }
                    msg.text.push_str(&note);
                }
                if msg.text.is_empty() {
                    continue;
                }
                let text = msg.text.clone();
                let cmd = extract_command(&text, &msg.quote);
                match cmd {
                    Command::Unknown => {
                        // Not a command — treat as LLM chat
                        dm_chats.push((sender, text_with_quote(&msg, &archive), msg));
                    }
                    _ => {
                        // It's a command — route it, reply to sender
                        commands.push((sender, cmd, user_name));
                    }
                }
            }
        }

        for id in &received_files {
            signal::delete_attachment(&config.attachments_dir, id);
        }

        archive.trim();

        // Process commands (from both groups and DMs)
        for (target_id, cmd, user_name) in &commands {
            // Refresh groups if target looks like an unknown group ID
            if find_group(&groups, target_id).is_none()
                && (target_id.contains('=') || target_id.starts_with("group."))
            {
                if let Ok(new_groups) = signal::list_groups() {
                    if !new_groups.is_empty() {
                        println!("Groups refreshed: {} group(s)", new_groups.len());
                        groups = new_groups;
                    }
                }
            }

            let group = find_group(&groups, target_id);
            let send_id = group.map(|g| g.id.as_str()).unwrap_or(target_id.as_str());
            let context_name = group.map(|g| g.name.as_str()).unwrap_or("DM");
            println!(
                "Command in a {}",
                if group.is_some() { "group" } else { "DM" }
            );
            // With a persona picked, everything the model writes is in the character's voice
            let persona = cards.active(target_id);
            let task_prompt = |base: &str| {
                persona_task_prompt(persona.as_ref(), user_name, group.is_some(), base)
            };

            match cmd {
                Command::Help => {
                    let is_dm = group.is_none();
                    let prefix = if is_dm { "" } else { "@bot " };
                    let fact_check_line = if is_dm {
                        "".to_string()
                    } else {
                        "*Reply + @bot is this true?* — Fact-check a message\n".to_string()
                    };
                    let dm_note = if is_dm {
                        "\n_In DMs, just type the command directly. Or send any message to chat._"
                    } else {
                        ""
                    };
                    if let Err(e) = signal::send_message(send_id,
                        &format!(
                            "_Just ask: I search, read links, look at pictures, draw, make \
                             songs, answer voice messages and calls, and call you when you ask._\n\n\
                             **Shortcuts:**\n\n\
                             *{}summarize* — Summarize messages\n\
                             *{}search <query>* — Search the web\n\
                             *{}imagine <prompt>* — Generate an image\n\
                             *{}models* — List available LLMs\n\
                             *{}use <model>* — Switch LLM (use default resets)\n\
                             *{}connection* — List hosts; *{}connection <n>* — Pick one\n\
                             *{}voices* — List voices; *{}voice <name>* — Pick one\n\
                             *{}stay* — Join the conversation and listen\n\
                             *{}shut* — Leave and wipe session memory\n\
                             *{}reset* — Forget the conversation and start fresh\n\
                             {}\
                             *{}list characters* — Show this chat's character cards\n\
                             *{}persona <n>* — Speak as character n (0 = plain me)\n\
                             *{}persona* — Show the current persona\n\
                             *{}remove character <n>* — Delete a character card\n\
                             _To add a character, send its card PNG{} (on desktop, renamed to .card)._\n\
                             *{}help* — Show this help message\n\n\
                             _{}_\n_Persona: {}_{}",
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            fact_check_line,
                            prefix,
                            prefix,
                            prefix,
                            prefix,
                            if is_dm {
                                ""
                            } else {
                                " and tag me in its caption"
                            },
                            prefix,
                            state_line(group_models.get(target_id), &config.model),
                            persona.as_ref().map(|c| c.name.as_str()).unwrap_or("none"),
                            dm_note
                        ),
                    ) {
                        eprintln!("Failed to send help: {}", e);
                    }
                }
                Command::Models => {
                    match webui::list_models(
                        &config.webui_host,
                        config.webui_port,
                        &config.webui_api_key,
                    ) {
                        Ok(models) => {
                            let current =
                                &webui::chat_models(group_models.get(target_id), &config.model);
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
                            let _ = signal::send_message(
                                send_id,
                                &format!(
                                    "**Available models:**\n\n{}\n\n_Use: @bot use <model>_",
                                    list
                                ),
                            );
                        }
                        Err(e) => {
                            let _ = signal::send_message(
                                send_id,
                                &format!("Failed to list models: {}", e),
                            );
                        }
                    }
                }
                Command::Voices => {
                    let prefix = if group.is_none() { "" } else { "@bot " };
                    let key = voice::key(target_id, persona.as_ref().map(|c| c.name.as_str()));
                    let current = match group_models.get(&key).and_then(voice::find) {
                        Some(v) => format!("*{}* (chosen)", v.name),
                        None if persona.is_some() => "picked to fit the persona".to_string(),
                        None => format!("*{}* (default)", voice::default_voice().name),
                    };
                    let _ = signal::send_message(
                        send_id,
                        &format!(
                            "**Voices** (for voice messages and calls)\n\n{}\n\nNow: {}\n\n\
                             _{}voice <name> picks one{}; {}voice auto goes back._",
                            voice::catalog(),
                            current,
                            prefix,
                            if persona.is_some() {
                                " for this persona"
                            } else {
                                ""
                            },
                            prefix
                        ),
                    );
                }
                Command::Voice(name) => {
                    let key = voice::key(target_id, persona.as_ref().map(|c| c.name.as_str()));
                    if name == "auto" || name == "default" {
                        group_models.remove(&key);
                        let _ = signal::send_message(
                            send_id,
                            if persona.is_some() {
                                "Voice back to the one that fits the persona."
                            } else {
                                "Voice back to the default."
                            },
                        );
                    } else if let Some(v) = voice::find(name) {
                        println!("Voice switched");
                        group_models.set(&key, v.name);
                        let sample =
                            format!("Hi, I'm {}. This is how I'll sound from now on.", v.name);
                        let sent = voice::voice_note(&sample, v)
                            .and_then(|aac| signal::send_voice_note(send_id, &aac, &sample, None));
                        if let Err(e) = sent {
                            eprintln!("Voice sample failed: {}", e);
                            let _ = signal::send_message(
                                send_id,
                                &format!("Voice switched to *{}*.", v.name),
                            );
                        }
                    }
                }
                Command::Connection(arg) => {
                    let prefix = if group.is_none() { "" } else { "@bot " };
                    let raw = group_models.get(target_id).map(str::to_string);
                    let reply = match arg {
                        None => connections_text(raw.as_deref(), &config.model, prefix),
                        Some(a) => match pick_connection(a, webui::connections().len()) {
                            Ok(n) => {
                                let choice = webui::Choice {
                                    connection: n,
                                    model: None,
                                };
                                if n == 0 {
                                    group_models.remove(target_id);
                                } else {
                                    group_models.set(target_id, &choice.encode());
                                }
                                format!(
                                    "{}\n\n{}",
                                    state_line(Some(&choice.encode()), &config.model),
                                    connections_text(Some(&choice.encode()), &config.model, prefix)
                                )
                            }
                            Err(e) => e,
                        },
                    };
                    let _ = signal::send_message(send_id, &reply);
                }
                Command::Use(model_name) if model_name.eq_ignore_ascii_case("default") => {
                    let mut choice = webui::Choice::parse(group_models.get(target_id));
                    choice.model = None;
                    if choice.connection == 0 {
                        group_models.remove(target_id);
                    } else {
                        group_models.set(target_id, &choice.encode());
                    }
                    let _ = signal::send_message(
                        send_id,
                        &format!(
                            "Back to the default model. {}",
                            state_line(Some(&choice.encode()), &config.model)
                        ),
                    );
                }
                Command::Use(model_name)
                    if model_name.len() == 1
                        && model_name.chars().all(|c| c.is_ascii_alphabetic()) =>
                {
                    let prefix = if group.is_none() { "" } else { "@bot " };
                    let mut choice = webui::Choice::parse(group_models.get(target_id));
                    let reply = match choice.pinned() {
                        None => format!(
                            "Pick a connection first with *{}connection <number>*; its models are lettered.",
                            prefix
                        ),
                        Some(c) => {
                            let i = (model_name.to_ascii_lowercase().as_bytes()[0] - b'a') as usize;
                            match c.models.get(i) {
                                Some(m) => {
                                    choice.model = Some(m.clone());
                                    group_models.set(target_id, &choice.encode());
                                    format!("Now answering with *{}* on {}.", m, c.name)
                                }
                                None => format!(
                                    "{} has {} model(s): a to {}.",
                                    c.name,
                                    c.models.len(),
                                    (b'a' + c.models.len().saturating_sub(1) as u8) as char
                                ),
                            }
                        }
                    };
                    let _ = signal::send_message(send_id, &reply);
                }
                Command::Use(model_name) => {
                    // Validate the model exists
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
                        println!("Model switched to '{}'", model_name);
                        let mut choice = webui::Choice::parse(group_models.get(target_id));
                        choice.model = Some(model_name.clone());
                        group_models.set(target_id, &choice.encode());
                        let _ = signal::send_message(
                            send_id,
                            &format!("Model switched to *{}* for this group.", model_name),
                        );
                    } else {
                        let _ = signal::send_message(
                            send_id,
                            &format!(
                                "Unknown model '{}'. Use *@bot models* to see available models.",
                                model_name
                            ),
                        );
                    }
                }
                Command::Summarize => {
                    let model = &webui::chat_models(group_models.get(target_id), &config.model);
                    if let Some(stored) = store.remove(target_id) {
                        send_typing(&config, send_id);
                        println!("Summarization requested");
                        summarize_and_send(
                            &config,
                            send_id,
                            context_name,
                            &stored,
                            model,
                            &task_prompt(&config.summary_prompt),
                            &archive,
                        );
                    } else {
                        let _ = signal::send_message(send_id, "No messages to summarize yet.");
                    }
                }
                Command::Search(query) => {
                    let model = &webui::chat_models(group_models.get(target_id), &config.model);
                    send_typing(&config, send_id);
                    println!("Search requested");
                    handle_search(
                        &config,
                        send_id,
                        query,
                        model,
                        &task_prompt(&config.search_prompt),
                    );
                }
                Command::Imagine(prompt) => {
                    if IMAGE_BUSY.swap(true, Ordering::SeqCst) {
                        let _ = signal::send_message(
                            send_id,
                            "Another image is still being generated. Try again in a moment.",
                        );
                    } else {
                        send_typing(&config, send_id);
                        println!("Image generation requested");
                        // Off the event loop, so the bot keeps answering while it renders
                        let (cfg, to, prompt) =
                            (config.clone(), send_id.to_string(), prompt.clone());
                        thread::spawn(move || {
                            handle_imagine(&cfg, &to, &prompt);
                            IMAGE_BUSY.store(false, Ordering::SeqCst);
                        });
                    }
                }
                Command::FactCheck { claim, ref quote } => {
                    let model = &webui::chat_models(group_models.get(target_id), &config.model);
                    send_typing(&config, send_id);
                    let chain = build_reply_chain(target_id, quote, &archive, 50);
                    let _ = claim;
                    println!(
                        "Fact-check requested ({} messages in the thread)",
                        chain.len()
                    );
                    handle_fact_check(
                        &config,
                        send_id,
                        &chain,
                        model,
                        &task_prompt(&config.fact_check_prompt),
                    );
                }
                Command::FactCheckUsage => {
                    let _ = signal::send_message(send_id,
                        "To fact-check, *reply* to the message you want to check and tag me with exactly: *@bot is this true?*",
                    );
                }
                Command::Stay => {
                    if sessions.is_stay_active(target_id) {
                        let _ = signal::send_message(
                            send_id,
                            "I'm already here. Use *@bot shut* to make me leave.",
                        );
                    } else {
                        let model = &webui::chat_models(group_models.get(target_id), &config.model);
                        let already_seen = store.get(target_id.as_str()).map_or(0, |m| m.len());
                        sessions.start_stay(target_id, model, already_seen);
                        group_models.set(&stay_key(target_id), "1");
                        {
                            // Seed with recent messages from archive
                            let recent: String = archive
                                .values()
                                .filter(|m| m.group_id.as_deref() == Some(target_id))
                                .collect::<Vec<_>>()
                                .iter()
                                .rev()
                                .take(100)
                                .rev()
                                .map(|m| {
                                    let name = sender_label(m);
                                    format!("{}: {}", name, m.text)
                                })
                                .collect::<Vec<_>>()
                                .join("\n");

                            if let Some(session) = sessions.stay_sessions.get_mut(target_id) {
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
                                        content: "Got it.".to_string(),
                                    });
                                }
                            }

                            println!("Stay mode activated");
                            let _ = signal::send_message(send_id,
                                "Stay mode on: I'll respond to what happens here. *@bot shut* turns it off.",
                            );
                        }
                    }
                }
                Command::Reset => {
                    roleplay.remove(target_id);
                    dm_unsent.remove(target_id);
                    sessions.end_dm(target_id);
                    sessions.reset_stay_history(target_id);
                    if let Some(s) = sessions.stay_sessions.get_mut(target_id) {
                        s.processed = store.get(target_id).map_or(0, Vec::len);
                    }
                    reset_at.insert(target_id.clone(), scheduler::now_timestamp() as i64 * 1000);
                    println!("Conversation reset");
                    let _ = signal::send_message(
                        send_id,
                        "Fresh start: I've forgotten our conversation so far.",
                    );
                }
                Command::Shut => {
                    if sessions.is_stay_active(target_id) {
                        sessions.end_stay(target_id);
                        group_models.remove(&stay_key(target_id));
                        println!("Stay mode deactivated");
                        let _ = signal::send_message(
                            send_id,
                            "Session ended. All conversation memory wiped.",
                        );
                    } else {
                        let _ = signal::send_message(
                            send_id,
                            "I'm not in stay mode. Use *@bot stay* first.",
                        );
                    }
                }
                Command::ListCharacters => {
                    list_characters(&config, &mut cards, target_id, send_id, group.is_some());
                }
                Command::Persona(arg) => {
                    let prefix = command_prefix(&config, group.is_some());
                    let reply = match arg {
                        None => match cards.persona(target_id) {
                            0 => format!(
                                "No persona: I'm plain {}. Pick one with *{}persona <number>* (see *{}list characters*).",
                                config.bot_name, prefix, prefix
                            ),
                            n => match cards.card(target_id, n) {
                                Ok(card) => format!("Current persona: {}. *{}*", n, card.name),
                                Err(e) => e,
                            },
                        },
                        Some(arg) => match resolve_card(&mut cards, target_id, arg)
                            .and_then(|n| cards.set_persona(target_id, n).map(|_| n))
                        {
                            Ok(n) => {
                                // A new persona starts a fresh conversation
                                roleplay.remove(target_id);
                                dm_unsent.remove(target_id);
                                sessions.reset_stay_history(target_id);
                                sessions.end_dm(target_id);
                                println!("Persona switched to {}", n);
                                match n {
                                    0 => format!("Persona off. I'm plain {} again.", config.bot_name),
                                    n => match cards.card(target_id, n) {
                                        Ok(card) => {
                                            // Its voice is picked now, so a call needn't wait
                                            let (chat, picked, model) = (
                                                target_id.to_string(),
                                                card.clone(),
                                                webui::chat_models(
                                                    group_models.get(target_id),
                                                    &config.model,
                                                ),
                                            );
                                            std::thread::spawn(move || {
                                                voice::choose(&chat, None, Some(&picked), &model);
                                            });
                                            format!("Now speaking as *{}* (character {}).", card.name, n)
                                        }
                                        Err(e) => e,
                                    },
                                }
                            }
                            Err(e) => e,
                        },
                    };
                    let _ = signal::send_message(send_id, &reply);
                }
                Command::RemoveCharacter(arg) => {
                    let prefix = command_prefix(&config, group.is_some());
                    let reply = match arg {
                        None => format!("Which one? *{}remove character <number>*", prefix),
                        Some(arg) => {
                            let before = cards.persona(target_id);
                            match resolve_card(&mut cards, target_id, arg).and_then(|n| {
                                if n == 0 {
                                    Err("Character 0 is plain me; it can't be removed.".to_string())
                                } else {
                                    cards.remove(target_id, n).map(|card| (n, card))
                                }
                            }) {
                                Ok((n, card)) => {
                                    println!("Character removed");
                                    let mut reply = format!(
                                        "Removed *{}* and deleted its card. Characters after {} moved up one number.",
                                        card.name, n
                                    );
                                    if before == n {
                                        roleplay.remove(target_id);
                                        sessions.reset_stay_history(target_id);
                                        sessions.end_dm(target_id);
                                        reply.push_str(&format!(
                                            " It was the active persona, so I'm plain {} again.",
                                            config.bot_name
                                        ));
                                    }
                                    reply
                                }
                                Err(e) => e,
                            }
                        }
                    };
                    let _ = signal::send_message(send_id, &reply);
                }
                Command::Unknown => {
                    let _ = signal::send_message(
                        send_id,
                        "Unknown command. Tag me with *help* to see available commands.",
                    );
                }
            }
        }

        // Handle stay mode — check if bot should respond in active groups
        {
            // Auto-shutdown idle stay sessions (6 min timeout)
            let expired = sessions.expire_idle_stays();
            for id in &expired {
                group_models.remove(&stay_key(id));
                let group = find_group(&groups, id);
                let send_id = group.map(|g| g.id.as_str()).unwrap_or(id.as_str());
                println!("Stay mode auto-expired (idle timeout)");
                let _ = signal::send_message(
                    send_id,
                    "_Session ended (idle timeout). All conversation memory wiped._",
                );
            }

            // Groups where someone tagged the bot this round. With stay active the tagged message
            // joins the stay conversation (answered there); otherwise it gets a one-off reply.
            let mut tagged_in: Vec<String> = Vec::new();
            for (group_id, msg) in mention_chats.drain(..) {
                if sessions.is_stay_active(&group_id) {
                    tagged_in.push(group_id.clone());
                    store.entry(group_id).or_default().push(msg);
                    continue;
                }
                let group = find_group(&groups, &group_id);
                let send_id = group
                    .map(|g| g.id.clone())
                    .unwrap_or_else(|| group_id.clone());
                if !reply_budget.allow(&group_id, scheduler::now_timestamp()) {
                    println!("Reply budget spent, not answering the tag");
                    store.entry(group_id).or_default().push(msg);
                    continue;
                }
                send_typing(&config, &send_id);
                let model = &webui::chat_models(group_models.get(&group_id), &config.model);
                let (candidates, context) = recent_context(
                    store.get(&group_id),
                    20,
                    reset_at.get(&group_id).copied().unwrap_or(0),
                );
                let mut candidates = candidates.to_vec();
                candidates.push(msg.clone());
                let name = sender_label(&msg);
                let user_message = format!(
                    "Recent messages in the group:\n{}\n\n#{} {} says to you: {}\n\n{}",
                    context,
                    candidates.len(),
                    name,
                    text_with_quote(&msg, &archive),
                    ANSWER_ACTIONS_HINT
                );
                let known = people.get(&group_id).map(|p| p.as_slice()).unwrap_or(&[]);
                agent::set_requester(
                    msg.sender_uuid.as_deref().unwrap_or(&msg.sender),
                    sender_label(&msg),
                );
                let reply = match cards.active(&group_id) {
                    // The tagged message is already in the persona conversation
                    Some(card) => persona_reply(
                        &config,
                        &card,
                        model,
                        roleplay.entry(group_id.clone()).or_default(),
                        name,
                        true,
                        &persona_notes(&card, true, known),
                        &send_id,
                    ),
                    None => agent::complete(
                        model,
                        &[
                            memory::ChatMessage::new(
                                "system",
                                &group_reply_prompt(&config.bot_name, known),
                            ),
                            memory::ChatMessage::new("user", &user_message),
                        ],
                        Some(0.3),
                        &send_id,
                    ),
                };
                match reply {
                    Ok(reply) => {
                        let persona = cards.active(&group_id);
                        let speech =
                            speech_for(&config, &group_models, &group_id, persona.as_ref());
                        deliver(&send_id, &reply, known, &candidates, &msg, true, &speech);
                    }
                    Err(e) => {
                        // Spoken to: never stay silent
                        eprintln!("Tag reply failed: {}", e);
                        let _ = signal::send_message(
                            &send_id,
                            &format!(
                                "Sorry, I couldn't put an answer together just now. Try asking again?{}",
                                failure_hint(group_models.get(&group_id))
                            ),
                        );
                    }
                }
                store.entry(group_id).or_default().push(msg);
            }

            let bot_name_lower = config.bot_name.to_lowercase();
            let stay_group_ids: Vec<String> = sessions.stay_sessions.keys().cloned().collect();
            for group_id in stay_group_ids {
                // Only messages the stay session hasn't seen yet
                let stored = store.get(&group_id).map(|m| m.as_slice()).unwrap_or(&[]);
                let Some(session) = sessions.stay_sessions.get_mut(&group_id) else {
                    continue;
                };
                if session.processed > stored.len() {
                    // The store was drained (summarize) since the last look
                    session.processed = 0;
                }
                let fresh = &stored[session.processed..];
                if fresh.is_empty() {
                    continue;
                }
                // Answer a burst once it's over, unless someone spoke to the bot
                let quiet = last_message_at
                    .get(&group_id)
                    .is_none_or(|t| t.elapsed() >= STAY_DEBOUNCE);
                if !quiet && !tagged_in.contains(&group_id) {
                    continue;
                }
                let fresh_msgs = fresh.to_vec();

                // Called by name: the persona's first (that's who it is here), or its own
                let persona_name = match cards.persona(&group_id) {
                    0 => None,
                    n => cards.card(&group_id, n).ok().and_then(|c| {
                        c.name
                            .split_whitespace()
                            .next()
                            .map(str::to_lowercase)
                            .filter(|f| f.chars().count() >= 3)
                    }),
                };
                let names: Vec<&str> = persona_name
                    .as_deref()
                    .into_iter()
                    .chain(Some(bot_name_lower.as_str()).filter(|n| !n.is_empty()))
                    .collect();
                let addressed = tagged_in.contains(&group_id)
                    || fresh.iter().any(|m| {
                        let text = m.text.to_lowercase();
                        names.iter().any(|n| text.contains(n))
                    });
                // Staying means listening, not jumping into other people's exchanges. Leave the
                // messages unprocessed so they become context when someone does address the bot.
                if !addressed {
                    continue;
                }
                session.processed = stored.len();
                let recent = numbered_lines(fresh);
                let known = people.get(&group_id).map(|p| p.as_slice()).unwrap_or(&[]);
                if let Some(last) = fresh.last() {
                    agent::set_requester(
                        last.sender_uuid.as_deref().unwrap_or(&last.sender),
                        sender_label(last),
                    );
                }
                let recent = format!(
                    "{}\n\n{}\n{}",
                    recent,
                    tagging_hint(known),
                    ANSWER_ACTIONS_HINT
                );
                let persona = cards.active(&group_id);
                let system_prompt = match &persona {
                    Some(card) => {
                        let speaker = fresh
                            .last()
                            .map(|m| sender_label(m).to_string())
                            .unwrap_or_else(|| "Someone".to_string());
                        let lines: Vec<String> = fresh.iter().map(display_text).collect();
                        let notes = persona_notes(card, true, known);
                        let setting = tavern::Setting {
                            user: &speaker,
                            group: true,
                            notes: &notes,
                        };
                        format!(
                            "{}\n\n{}",
                            card.definition(&setting, &lines, 0),
                            memory::STAY_PERSONA_RULES
                        )
                    }
                    None => memory::STAY_SYSTEM_PROMPT.to_string(),
                };

                sessions.touch_stay(&group_id);
                if !reply_budget.allow(&group_id, scheduler::now_timestamp()) {
                    println!("Reply budget spent, staying quiet");
                    continue;
                }

                if let Some(session) = sessions.stay_sessions.get_mut(&group_id) {
                    match memory::should_respond(
                        session,
                        &recent,
                        &system_prompt,
                        &config.webui_host,
                        config.webui_port,
                        &config.webui_api_key,
                        Some(&group_id),
                    ) {
                        Ok(Some(response)) => {
                            let response = match &persona {
                                Some(card) => {
                                    let reply = card.clean_reply(&response);
                                    let log = roleplay.entry(group_id.clone()).or_default();
                                    log.push(memory::ChatMessage::new("assistant", &reply));
                                    memory::trim_history(log);
                                    reply
                                }
                                None => response,
                            };
                            let group = find_group(&groups, &group_id);
                            let send_id = group.map(|g| g.id.as_str()).unwrap_or(group_id.as_str());
                            match fresh_msgs.last() {
                                Some(last) => deliver(
                                    send_id,
                                    &response,
                                    known,
                                    &fresh_msgs,
                                    last,
                                    true,
                                    &speech_for(
                                        &config,
                                        &group_models,
                                        &group_id,
                                        persona.as_ref(),
                                    ),
                                ),
                                None => {
                                    let _ = signal::send_message_tagging(send_id, &response, known);
                                }
                            }
                        }
                        Ok(None) => {
                            // Being spoken to always gets an answer, never a silent "thought".
                            let _ = signal::send_message(
                                send_id_for(&groups, &group_id),
                                "I missed that—say it again?",
                            );
                        }
                        Err(e) => {
                            eprintln!("Stay mode error: {}", e);
                            if addressed {
                                let _ = signal::send_message(
                                    send_id_for(&groups, &group_id),
                                    &format!(
                                        "Sorry, I couldn't put an answer together just now. Try asking again?{}",
                                        failure_hint(group_models.get(&group_id))
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }

        // Handle DM chats: one latest-context answer per sender, never one answer per message.
        let mut dm_bursts: Vec<(String, String, Vec<signal::Message>)> = Vec::new();
        for (sender, text, msg) in dm_chats {
            push_dm_burst(&mut dm_bursts, sender, text, msg);
        }
        for (sender, text, burst) in &dm_bursts {
            let Some(msg) = burst.last() else {
                continue;
            };
            println!("DM received");
            send_typing(&config, sender);
            let model = &webui::chat_models(group_models.get(sender), &config.model);
            let user_name = sender_label(msg);
            agent::set_requester(sender, user_name);

            let revise_unsent = dm_unsent.remove(sender).unwrap_or(false);
            let prompt = dm_burst_prompt(text, revise_unsent);
            let persona = cards.active(sender);
            let reply = match persona.clone() {
                Some(card) => {
                    let log = roleplay.entry(sender.clone()).or_default();
                    push_user_line(log, &prompt);
                    persona_reply(
                        &config,
                        &card,
                        model,
                        log,
                        user_name,
                        false,
                        &persona_notes(&card, false, &[]),
                        sender,
                    )
                }
                None => memory::chat_in_session(
                    sessions.get_or_create_dm(sender, model),
                    &prompt,
                    &format!("{}\n\n{}", config.dm_prompt, DM_REACT_HINT),
                    &config.webui_host,
                    config.webui_port,
                    &config.webui_api_key,
                    Some(sender),
                ),
            };

            // A call picks the conversation up from here
            match &persona {
                Some(_) => {
                    if let Some(log) = roleplay.get(sender) {
                        call::note_history(sender, user_name, log);
                    }
                }
                None => {
                    if let Some(session) = sessions.dm_sessions.get(sender) {
                        call::note_history(sender, user_name, &session.messages);
                    }
                }
            }
            match reply {
                Ok(response) => {
                    if let Err(e) = drain_deferred_events(
                        &own_ids,
                        &mut deferred_messages,
                        &mut deferred_reactions,
                        &mut deferred_files,
                    ) {
                        eprintln!("{}", e);
                        std::process::exit(1);
                    }
                    if newer_dm_for(&deferred_messages, sender) {
                        // The completed answer remains in history, but is stale and must not go
                        // out. The next burst revises it with every newer message.
                        dm_unsent.insert(sender.clone(), true);
                        continue;
                    }
                    deliver(
                        sender,
                        &response,
                        &[],
                        burst,
                        msg,
                        false,
                        &speech_for(&config, &group_models, sender, persona.as_ref()),
                    );
                }
                Err(e) => {
                    eprintln!("DM chat failed: {}", e);
                    let _ = signal::send_message(
                        sender,
                        &format!(
                            "Sorry, I couldn't answer that right now. Please try again.{}",
                            failure_hint(group_models.get(sender))
                        ),
                    );
                }
            }
        }

        // Check if scheduled time has passed
        let now = scheduler::now_timestamp();
        if now >= next_scheduled {
            println!("--- Scheduled summarization ---");
            let internal_ids: Vec<String> = store.keys().cloned().collect();
            for internal_id in internal_ids {
                if let Some(stored) = store.remove(&internal_id) {
                    let group = find_group(&groups, &internal_id);
                    let send_id = group.map(|g| g.id.as_str()).unwrap_or(internal_id.as_str());
                    let group_name = group.map(|g| g.name.as_str()).unwrap_or("unknown");
                    let model = &webui::chat_models(group_models.get(&internal_id), &config.model);
                    let persona = cards.active(&internal_id);
                    let prompt = persona_task_prompt(
                        persona.as_ref(),
                        "everyone",
                        true,
                        &config.scheduled_summary_prompt,
                    );
                    summarize_and_send(
                        &config, send_id, group_name, &stored, model, &prompt, &archive,
                    );
                }
            }
            next_scheduled = scheduler::next_run_timestamp(config.schedule);
            println!("Next scheduled run at UNIX {}", next_scheduled);
        }
    }
}

/// Whether DM_ALLOW lets this sender talk to the bot, by number or UUID.
fn dm_allowed(config: &config::Config, msg: &signal::Message) -> bool {
    config.dm_allow.iter().any(|a| {
        a == "*"
            || a.eq_ignore_ascii_case(&msg.sender)
            || msg
                .sender_uuid
                .as_deref()
                .is_some_and(|u| a.eq_ignore_ascii_case(u))
    })
}

/// Read receipt, so the sender knows the bot picked their message up.
fn acknowledge(config: &config::Config, msg: &signal::Message) {
    if config.read_receipts {
        signal::read_receipt(&msg.sender, msg.timestamp);
    }
}

/// At most `max` chat replies per group within any `window` seconds.
struct ReplyBudget {
    max: usize,
    window: u64,
    sent: HashMap<String, Vec<u64>>,
}

impl ReplyBudget {
    fn new(max: usize, window: u64) -> Self {
        ReplyBudget {
            max,
            window,
            sent: HashMap::new(),
        }
    }

    /// Records a reply and returns true if the group still has budget.
    fn allow(&mut self, group_id: &str, now: u64) -> bool {
        let times = self.sent.entry(group_id.to_string()).or_default();
        times.retain(|t| now.saturating_sub(*t) < self.window);
        if times.len() >= self.max {
            return false;
        }
        times.push(now);
        true
    }
}

static BOT_IDENTITY: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

/// The bot's (UUID, display name), set once at startup.
fn bot_identity() -> &'static (String, String) {
    BOT_IDENTITY.get_or_init(|| (String::new(), "Crawly".to_string()))
}

/// Whether a "name" is really an identifier: a phone number or a Signal UUID. signal-cli fills
/// in the number when it knows no profile name (always the case for the bot itself).
fn is_identifier(name: &str) -> bool {
    let digits = name.chars().filter(|c| c.is_ascii_digit()).count();
    let phone = digits >= 6
        && name
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | ' ' | '-' | '(' | ')'));
    let uuid = name.len() == 36
        && name.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        && name.matches('-').count() == 4;
    phone || uuid
}

/// A display name that is safe to show the model: never a phone number or UUID.
fn person_name(name: Option<&str>) -> &str {
    match name.map(str::trim) {
        Some(n) if !n.is_empty() && !is_identifier(n) => n,
        _ => "Someone",
    }
}

/// The sender's display name, never their number.
fn sender_label(msg: &signal::Message) -> &str {
    person_name(msg.sender_name.as_deref())
}

/// Message text with Signal's mention placeholders (U+FFFC) replaced by "@Name". A tag of the
/// bot reads as its name and a tag without a real name as "@someone", so numbers never leak.
fn display_text(msg: &signal::Message) -> String {
    let mut names = msg.mentions.iter();
    let mut out = String::new();
    for c in msg.text.chars() {
        if c == '\u{FFFC}' {
            if let Some(m) = names.next() {
                out.push('@');
                if m.uuid == bot_identity().0 {
                    out.push_str(&bot_identity().1);
                } else if is_identifier(&m.name) {
                    out.push_str("someone");
                } else {
                    out.push_str(&m.name);
                }
            }
        } else {
            out.push(c);
        }
    }
    let mut out = out.trim().to_string();
    if !msg.reactions.is_empty() {
        let list: Vec<String> = msg
            .reactions
            .iter()
            .map(|(_, name, emoji)| format!("{} {}", person_name(name.as_deref()), emoji))
            .collect();
        out.push_str(&format!(" [reactions: {}]", list.join(", ")));
    }
    out
}

/// Messages by chat and timestamp, in memory only. Every lookup stays inside one chat: a quote's
/// timestamp comes from the sender's client, so a forged one must never reach another chat's
/// or a DM's messages.
#[derive(Default)]
struct Archive {
    messages: HashMap<(String, i64), signal::Message>,
}

impl Archive {
    fn insert(&mut self, chat: &str, msg: signal::Message) {
        self.messages.insert((chat.to_string(), msg.timestamp), msg);
    }

    fn get(&self, chat: &str, timestamp: i64) -> Option<&signal::Message> {
        if timestamp == 0 {
            return None;
        }
        self.messages.get(&(chat.to_string(), timestamp))
    }

    fn get_mut(&mut self, chat: &str, timestamp: i64) -> Option<&mut signal::Message> {
        self.messages.get_mut(&(chat.to_string(), timestamp))
    }

    fn values(&self) -> impl Iterator<Item = &signal::Message> {
        self.messages.values()
    }

    /// Keep the newest ~10k messages.
    fn trim(&mut self) {
        if self.messages.len() <= 12000 {
            return;
        }
        let mut keys: Vec<(String, i64)> = self.messages.keys().cloned().collect();
        keys.sort_by_key(|(_, ts)| *ts);
        let excess = self.messages.len() - 10000;
        for key in keys.into_iter().take(excess) {
            self.messages.remove(&key);
        }
    }
}

/// The chat a received message belongs to: its group, or the DM with its sender.
fn chat_of(msg: &signal::Message) -> String {
    msg.group_id.clone().unwrap_or_else(|| msg.sender.clone())
}

/// Longest reply chain shown to the model.
const MAX_CHAIN: usize = 12;

/// The message's text, plus the chain of messages it replies to (oldest first). Swipe-replies
/// are how people point the bot at older messages; the direct quote travels with the message,
/// so at least that works even for messages from before a restart.
fn text_with_quote(msg: &signal::Message, archive: &Archive) -> String {
    let text = display_text(msg);
    let Some(q) = &msg.quote else {
        return text;
    };
    let chat = chat_of(msg);
    let clip = |t: &str| -> String { t.chars().take(4000).collect() };
    let mut chain: Vec<String> = Vec::new(); // newest first
    let mut next = match archive.get(&chat, q.id) {
        Some(m) => {
            chain.push(format!("{}: {}", sender_label(m), clip(&display_text(m))));
            m.quote.as_ref().map(|q| q.id)
        }
        None => {
            let text = q.text.replace('\u{FFFC}', "@someone");
            chain.push(format!("{}: {}", person_name(Some(&q.author)), clip(&text)));
            None
        }
    };
    while let Some(id) = next.filter(|&id| id != 0) {
        if chain.len() >= MAX_CHAIN {
            break;
        }
        let Some(m) = archive.get(&chat, id) else {
            break;
        };
        chain.push(format!("{}: {}", sender_label(m), clip(&display_text(m))));
        next = m.quote.as_ref().map(|q| q.id);
    }
    chain.reverse();
    let lead = if chain.len() == 1 {
        "This is a reply to:".to_string()
    } else {
        format!(
            "This is a reply in a thread of {} messages, oldest first:",
            chain.len()
        )
    };
    format!("{}\n({}\n{})", text, lead, chain.join("\n"))
}

/// Remembers the sender and everyone tagged in a group message (except the bot).
/// Tags and senders whose name is only a number or UUID (or missing) get the name the person
/// goes by in the group, or else an alias like "Member2". The alias joins `known`, so the model
/// writing "@Member2" becomes a real tag of that person, and no number reaches the model.
fn name_mentions(known: &mut Vec<(String, String)>, msg: &mut signal::Message, bot_uuid: &str) {
    for m in msg.mentions.iter_mut() {
        if is_identifier(&m.name) && !m.uuid.eq_ignore_ascii_case(bot_uuid) {
            m.name = name_or_alias(known, &m.uuid);
        }
    }
    let unnamed = msg
        .sender_name
        .as_deref()
        .is_none_or(|n| n.trim().is_empty() || is_identifier(n));
    if let (true, Some(uuid)) = (unnamed, msg.sender_uuid.clone()) {
        msg.sender_name = Some(name_or_alias(known, &uuid));
    }
}

fn name_or_alias(known: &mut Vec<(String, String)>, uuid: &str) -> String {
    if let Some((name, _)) = known.iter().find(|(_, u)| u.eq_ignore_ascii_case(uuid)) {
        return name.clone();
    }
    let alias = (1..)
        .map(|n| format!("Member{}", n))
        .find(|a| !known.iter().any(|(name, _)| name == a))
        .expect("a free alias");
    known.push((alias.clone(), uuid.to_string()));
    alias
}

fn learn_people(known: &mut Vec<(String, String)>, msg: &signal::Message, bot_uuid: &str) {
    let mut seen: Vec<(String, String)> = msg
        .mentions
        .iter()
        .map(|m| (m.name.clone(), m.uuid.clone()))
        .collect();
    if let (Some(name), Some(uuid)) = (&msg.sender_name, &msg.sender_uuid) {
        seen.push((name.clone(), uuid.clone()));
    }
    for (name, uuid) in seen {
        if uuid == bot_uuid || name.trim().is_empty() || is_identifier(&name) {
            continue;
        }
        match known.iter_mut().find(|(_, u)| *u == uuid) {
            Some(entry) => entry.0 = name,
            None => known.push((name, uuid)),
        }
    }
}

/// Tells the model how to tag people and who can be tagged.
fn tagging_hint(known: &[(String, String)]) -> String {
    if known.is_empty() {
        return format!(
            "You can't tag anyone in this group yet. {}",
            SHORT_AND_COMMANDS
        );
    }
    let names: Vec<&str> = known.iter().map(|(n, _)| n.as_str()).collect();
    format!(
        "To tag (ping) someone, write @ followed by their name, e.g. @{}. \
         People you can tag: {}. Only those names work: @everyone and @someone don't exist, \
         so if the person isn't listed, use their name without the @. {}",
        names[0],
        names.join(", "),
        SHORT_AND_COMMANDS
    )
}

/// Every word of an answer is sent: thinking stays in the model's reasoning. Other bots in a
/// chat take commands like a terminal, so a command goes out alone.
const SHORT_AND_COMMANDS: &str = "Everything you write is sent to the chat exactly as written, \
     so think in your reasoning, never in the message: no narrating what you are about to do, \
     no \"let me try\", no explaining the format. Short is good; one word or one line is a fine \
     message. Some members are bots that take commands, like a terminal: to run a command on one, \
     your whole message is just the command, e.g. \"@Name /help\", with nothing before or after \
     it. Send one command per message, read its answer when it comes, then send the next.";

/// The lines of an answer that are commands to someone in the chat ("@Name /help"), when the
/// model wrapped them in talk anyway. Each goes out as its own message, without the talk.
fn command_lines(text: &str, known: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_matches('`').trim();
        let Some(rest) = line.strip_prefix('@') else {
            continue;
        };
        let is_command = known.iter().any(|(name, _)| {
            rest.strip_prefix(name.as_str())
                .map(|after| {
                    let after = after.trim_start();
                    after.starts_with('/') && after.len() > 1
                })
                .unwrap_or(false)
        });
        if is_command {
            out.push(line.to_string());
        }
    }
    out
}

/// The last `n` stored group messages, as the slice and as numbered "#N name: text" lines
/// the model can pick a message to reply to from.
fn recent_context(
    stored: Option<&Vec<signal::Message>>,
    n: usize,
    since: i64,
) -> (&[signal::Message], String) {
    let msgs = stored.map(|v| v.as_slice()).unwrap_or(&[]);
    let after_reset = msgs.partition_point(|m| m.timestamp < since);
    let window = &msgs[msgs.len().saturating_sub(n).max(after_reset)..];
    if window.is_empty() {
        (window, "(none)".to_string())
    } else {
        (window, numbered_lines(window))
    }
}

fn numbered_lines(msgs: &[signal::Message]) -> String {
    msgs.iter()
        .enumerate()
        .map(|(i, m)| format!("#{} {}: {}", i + 1, sender_label(m), display_text(m)))
        .collect::<Vec<_>>()
        .join("\n")
}

const ANSWER_ACTIONS_HINT: &str = "Your message goes out as a swipe-reply to the message you're \
     answering. To reply to a different one, start with [reply #N], N being the number shown \
     before it. You can also react to messages with any emoji, like people do, when it fits: \
     [react #N 😂] (without a number it reacts to the message you're answering). Reactions go \
     anywhere in your answer and several are fine; an answer can be just a reaction when that \
     says it all. Reactions others gave show as [reactions: ...] after a message.";

const DM_REACT_HINT: &str = "New messages are numbered #N. Normally write one plain answer to \
     the whole current conversation; to quote a specific message instead, start with [reply #N]. \
     You can react to their message with any emoji, like people do, when it fits: write [react 😂] \
     anywhere in your answer. An answer can be just a reaction when that says it all.";

/// What the model asked for besides its text: the message to swipe-reply to and emoji
/// reactions, both picked from the numbered `candidates` (no number: the default target).
struct Answer<'a> {
    reply_to: Option<&'a signal::Message>,
    /// (target, emoji); a None target means the default one
    reactions: Vec<(Option<&'a signal::Message>, String)>,
    text: String,
}

/// Splits the `[reply #N]` and `[react #N emoji]` markers off the model's answer. Markers
/// are always removed, so a bad number can't leak into the chat.
fn parse_answer<'a>(text: &str, candidates: &'a [signal::Message]) -> Answer<'a> {
    static MARK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = MARK.get_or_init(|| {
        regex::Regex::new(r"\[(reply|react)(?:\s*#?\s*(\d+))?\s*([^\]]{0,32})\]\s?")
            .expect("valid regex")
    });
    let pick = |n: Option<regex::Match>| {
        n.and_then(|n| n.as_str().parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| candidates.get(i))
    };
    let mut answer = Answer {
        reply_to: None,
        reactions: Vec::new(),
        text: String::new(),
    };
    for cap in re.captures_iter(text) {
        let emoji = cap[3].trim();
        if &cap[1] == "reply" {
            answer.reply_to = answer.reply_to.or(pick(cap.get(2)));
        } else if is_emoji(emoji) {
            answer.reactions.push((pick(cap.get(2)), emoji.to_string()));
        }
    }
    answer.text = re.replace_all(text, "").trim().to_string();
    answer
}

/// One emoji, possibly with modifiers or joined (👍🏽, 👨‍👩‍👧, 🇨🇿): no letters, digits or spaces.
fn is_emoji(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= 12
        && s.chars()
            .all(|c| !c.is_alphanumeric() && !c.is_whitespace() && !c.is_ascii())
}

/// Sends the model's answer: its reactions, then the text (unless it was only reactions). Groups
/// swipe-reply by default; DMs do so only when the model explicitly selected a quote. A voice
/// message is answered with one. `persona`: the text is roleplay, with actions that aren't spoken.
/// How a chat's answers sound when spoken.
struct Speech<'a> {
    chat: &'a str,
    persona: Option<&'a tavern::Card>,
    /// The voice they chose for this chat (and persona), if any
    chosen: Option<&'a str>,
    model: String,
}

fn speech_for<'a>(
    config: &'a config::Config,
    settings: &'a store::EncryptedStore,
    chat: &'a str,
    persona: Option<&'a tavern::Card>,
) -> Speech<'a> {
    Speech {
        chat,
        persona,
        chosen: settings.get(&voice::key(chat, persona.map(|c| c.name.as_str()))),
        model: webui::chat_models(settings.get(chat), &config.model),
    }
}

fn deliver(
    to: &str,
    raw: &str,
    known: &[(String, String)],
    candidates: &[signal::Message],
    default: &signal::Message,
    swipe: bool,
    speech: &Speech,
) {
    let persona = speech.persona.is_some();
    let answer = parse_answer(raw, candidates);
    let commands = command_lines(&answer.text, known);
    if !commands.is_empty() {
        for (target, emoji) in &answer.reactions {
            let _ = signal::send_reaction(to, emoji, target.unwrap_or(default));
        }
        for c in &commands {
            let _ = signal::send_message_tagging(to, c, known);
        }
        return;
    }
    for (target, emoji) in &answer.reactions {
        if let Err(e) = signal::send_reaction(to, emoji, target.unwrap_or(default)) {
            eprintln!("Reaction failed: {}", e);
        }
    }
    if answer.text.is_empty() {
        if answer.reactions.is_empty() {
            let _ = signal::send_message(to, "I missed that—say it again?");
        }
        return;
    }
    let target = answer.reply_to.unwrap_or(default);
    let quote = swipe || answer.reply_to.is_some();
    if target.voice_note && voice::enabled() {
        let (spoken, links) = voice::speakable(&answer.text, persona);
        if !spoken.is_empty() {
            let voice = voice::choose(speech.chat, speech.chosen, speech.persona, &speech.model);
            match voice::voice_note(&spoken, voice)
                .and_then(|aac| signal::send_voice_note(to, &aac, &spoken, quote.then_some(target)))
            {
                Ok(()) => {
                    // Links can't be heard
                    if !links.is_empty() {
                        let _ = signal::send_message(to, &links.join("\n"));
                    }
                    return;
                }
                Err(e) => eprintln!("Voice reply failed: {}", e),
            }
        }
    }
    let _ = if quote {
        signal::send_reply_tagging(to, &answer.text, known, answer.reply_to.unwrap_or(default))
    } else {
        signal::send_message_tagging(to, &answer.text, known)
    };
}

fn group_reply_prompt(bot_name: &str, known: &[(String, String)]) -> String {
    let name = if bot_name.is_empty() {
        "the bot"
    } else {
        bot_name
    };
    format!(
        "You are {}, a participant in a Signal group chat. Someone just spoke to you directly, \
         so always answer them. Be concise and natural, like a person in a chat, not an assistant. \
         Reply in the language they wrote in. Use markdown sparingly. \
         Use your tools when they help: search the web for anything current, make an image when \
         someone wants a picture. {}",
        name,
        tagging_hint(known)
    )
}

/// "@Crawly " in groups, nothing in DMs.
fn command_prefix(config: &config::Config, is_group: bool) -> String {
    if is_group {
        format!("@{} ", config.bot_name)
    } else {
        String::new()
    }
}

/// Whether an attachment may be a character card: any picture, or a file named like a card or
/// its JSON. The bytes decide in the end (`tavern::read_card_file`).
fn is_card_upload(a: &signal::Attachment) -> bool {
    let name = a.filename.as_deref().unwrap_or("").to_lowercase();
    a.content_type.starts_with("image/")
        || a.content_type == "application/json"
        || [".png", ".json", ".card"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

/// Voice messages and audio files.
fn is_audio(a: &signal::Attachment) -> bool {
    let name = a.filename.as_deref().unwrap_or("").to_lowercase();
    a.content_type.starts_with("audio/")
        || [".mp3", ".m4a", ".aac", ".ogg", ".opus", ".wav", ".flac"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

/// Largest audio file the bot listens to.
const MAX_LISTEN_BYTES: u64 = 50 * 1024 * 1024;

/// Runs `jobs` at the same time (each is a model call that mostly waits); results in order.
fn all_at_once<T: Send>(jobs: Vec<Box<dyn FnOnce() -> T + Send + '_>>) -> Vec<T> {
    if jobs.len() <= 1 {
        return jobs.into_iter().map(|j| j()).collect();
    }
    thread::scope(|scope| {
        let handles: Vec<_> = jobs.into_iter().map(|j| scope.spawn(j)).collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

/// Listens to the audio in a message, all clips at once; one note per clip for the
/// conversation.
fn listen(chat: &str, files: &[signal::Attachment], msg: &signal::Message) -> Vec<String> {
    let caption = display_text(msg);
    let mut jobs: Vec<Box<dyn FnOnce() -> String + Send + '_>> = Vec::new();
    for file in files {
        if file.size > MAX_LISTEN_BYTES {
            jobs.push(Box::new(|| {
                "[sent an audio file too big to listen to]".to_string()
            }));
            continue;
        }
        match signal::download_attachment(&file.id, chat) {
            Ok(bytes) => {
                println!("Audio received for listening");
                let name = file.filename.as_deref().unwrap_or("");
                let caption = caption.as_str();
                jobs.push(Box::new(move || {
                    agent::listen_to_audio(&bytes, name, caption)
                }));
            }
            Err(e) => eprintln!("Attachment download failed: {}", e),
        }
    }
    all_at_once(jobs)
}

/// What to tell someone whose upload isn't a usable card.
fn card_upload_error(e: &tavern::CardFileError) -> String {
    match e {
        tavern::CardFileError::PictureOnly(format) => format!(
            "I got a plain {} without the character data. Signal converts pictures before \
             sending, which strips it. Send the card so Signal can't touch it:\n\
             • *Desktop:* rename the file to end in *.card* (e.g. _world_rp.card_) and send that\n\
             • *Phone:* attach it with 📎 → *File*, not from the gallery\n\
             • Or send the card's *.json* file",
            format
        ),
        tavern::CardFileError::NotACard => {
            "That isn't a character card. Send a card PNG (renamed to *.card* on desktop) or its JSON file.".to_string()
        }
        tavern::CardFileError::Invalid(msg) => format!("That card is broken: {}.", msg.trim_end_matches('.')),
    }
}

/// Card number from "2" or a character name ("iris"); 0 means no persona.
fn resolve_card(cards: &mut cards::CardStore, chat: &str, arg: &str) -> Result<usize, String> {
    let arg = arg.trim().trim_start_matches('#');
    if let Ok(n) = arg.parse::<usize>() {
        return Ok(n);
    }
    let wanted = arg.to_lowercase();
    for n in 1..=cards.count(chat) {
        if let Ok(card) = cards.card(chat, n) {
            if card.name.to_lowercase() == wanted || card.display_name().to_lowercase() == wanted {
                return Ok(n);
            }
        }
    }
    Err(format!(
        "I don't have a character called '{}'. Use a number from the list.",
        arg
    ))
}

/// Largest picture the bot looks at.
const MAX_VIEW_BYTES: u64 = 20 * 1024 * 1024;

/// Whether a file is meant as a character card: its name or the message says so.
fn wants_card(a: &signal::Attachment, caption: &str) -> bool {
    let name = a.filename.as_deref().unwrap_or("").to_lowercase();
    let caption = caption.to_lowercase();
    name.ends_with(".card")
        || name.ends_with(".json")
        || ["card", "character", "persona", "karta", "postav"]
            .iter()
            .any(|w| name.contains(w) || caption.contains(w))
}

/// Files someone sent the bot. Character cards are saved (and confirmed); other pictures are
/// looked at, and come back as notes for the conversation.
/// Looks at plain pictures sent without a tag (stay mode). Never imports cards: that takes a
/// tag, so a card dropped into the chat isn't added behind anyone's back.
fn view_pictures(chat: &str, files: &[signal::Attachment], msg: &signal::Message) -> Vec<String> {
    let caption = display_text(msg);
    let mut jobs: Vec<Box<dyn FnOnce() -> String + Send + '_>> = Vec::new();
    for file in files {
        if file.size > MAX_VIEW_BYTES || wants_card(file, &caption) {
            continue;
        }
        let Ok(bytes) = signal::download_attachment(&file.id, chat) else {
            continue;
        };
        if let Err(tavern::CardFileError::PictureOnly(_)) = tavern::read_card_file(&bytes) {
            let name = file.filename.as_deref().unwrap_or("");
            let caption = caption.as_str();
            jobs.push(Box::new(move || {
                agent::view_sent_image(chat, &bytes, name, caption)
            }));
        }
    }
    all_at_once(jobs)
}

/// What a received sticker shows, as a note for the conversation.
fn see_sticker(chat: &str, msg: &signal::Message) -> String {
    let Some((pack, id)) = &msg.sticker else {
        return String::new();
    };
    match signal::sticker(pack, *id) {
        Ok(bytes) => agent::view_sent_image(chat, &bytes, "sticker", ""),
        Err(_) => "[sent a sticker]".to_string(),
    }
}

fn handle_files(
    config: &config::Config,
    cards: &mut cards::CardStore,
    chat: &str,
    files: &[signal::Attachment],
    is_group: bool,
    msg: &signal::Message,
) -> Vec<String> {
    let prefix = command_prefix(config, is_group);
    let caption = display_text(msg);
    // Pictures to look at, all at once after the cards are in
    let mut pictures: Vec<(Vec<u8>, &str)> = Vec::new();
    for file in files {
        let card_intent = wants_card(file, &caption);
        let limit = if card_intent {
            cards::MAX_CARD_BYTES as u64
        } else {
            MAX_VIEW_BYTES
        };
        if file.size > limit {
            let _ = signal::send_message(chat, "That file is too big for me to open.");
            continue;
        }
        let bytes = match signal::download_attachment(&file.id, chat) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Attachment download failed: {}", e);
                let _ = signal::send_message(
                    chat,
                    "I couldn't download that file. Please send it again.",
                );
                continue;
            }
        };
        let reply = match tavern::read_card_file(&bytes) {
            Ok(_) => match cards.add(chat, &bytes) {
                Ok(added) if added.duplicate => format!(
                    "*{}* is already character {}. Pick it with *{}persona {}*.",
                    added.card.name, added.number, prefix, added.number
                ),
                Ok(added) => {
                    println!("Character card added");
                    format!(
                        "Added *{}* as character {}. Pick it with *{}persona {}*.",
                        added.card.name, added.number, prefix, added.number
                    )
                }
                Err(e) => e,
            },
            // A plain picture: look at it, unless it was clearly meant as a card
            Err(tavern::CardFileError::PictureOnly(_)) if !card_intent => {
                println!("Image received for viewing");
                pictures.push((bytes, file.filename.as_deref().unwrap_or("")));
                continue;
            }
            Err(tavern::CardFileError::NotACard) if !card_intent => continue,
            Err(e) => card_upload_error(&e),
        };
        let _ = signal::send_message(chat, &reply);
    }
    let caption = caption.as_str();
    all_at_once(
        pictures
            .into_iter()
            .map(|(bytes, name)| -> Box<dyn FnOnce() -> String + Send + '_> {
                Box::new(move || agent::view_sent_image(chat, &bytes, name, caption))
            })
            .collect(),
    )
}

/// Send this chat's character cards as images, numbered in order (0 = no persona).
fn list_characters(
    config: &config::Config,
    cards: &mut cards::CardStore,
    chat: &str,
    send_id: &str,
    is_group: bool,
) {
    let prefix = command_prefix(config, is_group);
    let count = cards.count(chat);
    let active = cards.persona(chat);
    let mark = |n: usize| if n == active { " ✅" } else { "" };
    let send_text = |text: &str| {
        let _ = signal::send_message(send_id, text);
    };
    if count == 0 {
        send_text(&format!(
            "No characters in this chat yet. Send a character card PNG{} to add one.",
            if is_group {
                format!(" with *@{}* in the caption", config.bot_name)
            } else {
                String::new()
            }
        ));
        return;
    }

    // Signal albums hold a limited number of images; send the list in batches
    const BATCH: usize = 10;
    let numbers: Vec<usize> = (1..=count).collect();
    for (i, batch) in numbers.chunks(BATCH).enumerate() {
        let mut lines: Vec<String> = Vec::new();
        if i == 0 {
            lines.push("**Characters**".to_string());
            lines.push(format!("0. plain {}{}", config.bot_name, mark(0)));
        }
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        for &n in batch {
            match (cards.card(chat, n), cards.png(chat, n)) {
                (Ok(card), Ok(png)) => {
                    lines.push(format!("{}. {}{}", n, card.summary(), mark(n)));
                    if let Some(png) = png {
                        images.push((format!("{}-{}.png", n, file_slug(&card.name)), png));
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    eprintln!("Card {} unreadable: {}", n, e);
                    lines.push(format!("{}. (unreadable card)", n));
                }
            }
        }
        if i == numbers.len().div_ceil(BATCH) - 1 {
            lines.push(format!(
                "\n_Pick one with *{}persona <number>*; 0 turns the persona off._",
                prefix
            ));
        }
        let caption = lines.join("\n");
        let sent = if images.is_empty() {
            signal::send_message(send_id, &caption)
        } else {
            signal::send_images(send_id, &caption, &images)
        };
        if let Err(e) = sent {
            eprintln!("Failed to send the character list: {}", e);
        }
    }
}

fn file_slug(name: &str) -> String {
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "character".to_string()
    } else {
        slug.chars().take(40).collect()
    }
}

/// One DM burst per sender, in first-sender order. All texts and all reply candidates remain;
/// only the model invocation and delivery are coalesced.
fn push_dm_burst(
    bursts: &mut Vec<(String, String, Vec<signal::Message>)>,
    sender: String,
    text: String,
    msg: signal::Message,
) {
    if let Some((_, existing, messages)) = bursts.iter_mut().find(|(who, _, _)| *who == sender) {
        existing.push_str(&format!("\n#{} {}", messages.len() + 1, text));
        messages.push(msg);
    } else {
        bursts.push((sender, format!("#1 {}", text), vec![msg]));
    }
}

/// Whether a newly drained event is a newer DM from the sender whose answer is about to go out.
fn newer_dm_for(messages: &[signal::Message], sender: &str) -> bool {
    messages
        .iter()
        .any(|m| m.group_id.is_none() && m.sender == sender)
}

/// The whole new burst joins the existing session. A superseded answer is still in that session
/// as an unsent draft; revise it rather than sending it and then answering the new messages too.
fn dm_burst_prompt(text: &str, revise_unsent: bool) -> String {
    if revise_unsent {
        format!(
            "{}\n\n[More messages arrived before your last answer was sent. It remains above as \
             an unsent draft. Revise it using the whole conversation and every new message; send \
             only one answer to the latest context, not separate answers to individual messages.]",
            text
        )
    } else {
        text.to_string()
    }
}

/// Drain notifications that arrived while a model answer was being made, without a polling wait.
/// Nothing is interpreted here: the next round handles messages, reactions and files normally.
fn drain_deferred_events(
    own_ids: &[&str],
    messages: &mut Vec<signal::Message>,
    reactions: &mut Vec<signal::Reaction>,
    files: &mut Vec<String>,
) -> Result<(), String> {
    loop {
        match signal::next_event_now()? {
            rpc::Event::Notification(n) => {
                if let Some(env) = signal::envelope(&n) {
                    files.extend(signal::attachment_ids(env));
                    messages.extend(signal::parse_envelope(env, own_ids));
                    reactions.extend(signal::parse_reaction(env, own_ids));
                }
            }
            rpc::Event::Idle => return Ok(()),
        }
    }
}

/// Add a person's line to a persona conversation. Consecutive lines from people are merged
/// into one user turn, so turns keep alternating as chat models expect.
fn push_user_line(log: &mut Vec<memory::ChatMessage>, line: &str) {
    match log.last_mut() {
        Some(last) if last.role == "user" => {
            last.content.push('\n');
            last.content.push_str(line);
        }
        _ => log.push(memory::ChatMessage::new("user", line)),
    }
    memory::trim_history(log);
}

/// How the chat platform works, for the character's definition.
fn persona_notes(card: &tavern::Card, group: bool, known: &[(String, String)]) -> String {
    let me = card.display_name();
    let place = if group {
        format!(
            "This roleplay happens in a Signal group chat with several real people; their messages \
             are prefixed with their names. Write only {}'s next message, with no name prefix. {}",
            me,
            tagging_hint(known)
        )
    } else {
        format!(
            "This roleplay happens in a private Signal chat. Write only {}'s next message, with no name prefix. {}",
            me, SHORT_AND_COMMANDS
        )
    };
    format!(
        "{} {} {}",
        place,
        persona_tools_note(me, &bot_identity().1),
        DM_REACT_HINT
    )
}

/// A character plays the bot: tags of the bot address them, and the bot's tools are theirs.
fn persona_tools_note(me: &str, bot_name: &str) -> String {
    format!(
        "In this chat you, {me}, are the one people reach as @{bot}: a message to @{bot} is a \
         message to you, and there is no separate {bot} to hand anything to. You have tools (web \
         search, image generation and more). When someone asks you to find, check or research \
         something, or wants a picture, use the tools yourself and answer with what you found, \
         staying in character.",
        me = me,
        bot = bot_name
    )
}

/// The next persona reply for a conversation `log` (which already holds the latest message).
/// The character can use the agent's tools; images go to the chat `to`.
#[allow(clippy::too_many_arguments)]
fn persona_reply(
    _config: &config::Config,
    card: &tavern::Card,
    model: &str,
    log: &mut Vec<memory::ChatMessage>,
    user: &str,
    group: bool,
    notes: &str,
    to: &str,
) -> Result<String, String> {
    memory::compact(log, model);
    let setting = tavern::Setting { user, group, notes };
    let messages = card.build_messages(&setting, log);
    let reply = agent::complete(model, &messages, None, to)?;
    let reply = card.clean_reply(&reply);
    log.push(memory::ChatMessage::new("assistant", &reply));
    memory::trim_history(log);
    Ok(reply)
}

/// A task's system prompt; with a persona, prefixed by the character so it's done in their voice.
fn persona_task_prompt(card: Option<&tavern::Card>, user: &str, group: bool, base: &str) -> String {
    let Some(card) = card else {
        return base.to_string();
    };
    let setting = tavern::Setting {
        user,
        group,
        notes: "",
    };
    format!(
        "{}\n\n---\nStay fully in character as {} (voice, attitude, manner) while doing the task \
         below. Do the task properly; the character only changes how it is written.\n\n{}",
        card.definition(&setting, &[], 0),
        card.display_name(),
        base
    )
}

enum Command {
    Summarize,
    Search(String),
    Imagine(String),
    FactCheck {
        claim: String,
        quote: signal::Quote,
    },
    FactCheckUsage,
    Models,
    /// `connection` (list) or `connection <n|auto>` (pick)
    Connection(Option<String>),
    Use(String),
    /// `voices`, or `voice` (show)
    Voices,
    /// `voice <name>` or `voice auto`
    Voice(String),
    Stay,
    Shut,
    Reset,
    Help,
    ListCharacters,
    /// `persona` (show) or `persona <number|name>` (pick)
    Persona(Option<String>),
    RemoveCharacter(Option<String>),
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
    } else if matches!(
        lower.as_str(),
        "list characters"
            | "list character"
            | "list chars"
            | "characters"
            | "chars"
            | "list personas"
            | "personas"
    ) {
        Command::ListCharacters
    } else if lower == "persona" {
        Command::Persona(None)
    } else if let Some(arg) = strip_command_prefix(&lower, cleaned, "persona ") {
        Command::Persona(Some(arg))
    } else if lower.starts_with("remove character") || lower.starts_with("delete character") {
        let rest = cleaned["remove character".len()..]
            .trim()
            .trim_start_matches(['s', ' ']);
        Command::RemoveCharacter((!rest.is_empty()).then(|| rest.to_string()))
    } else if lower.starts_with("models")
        || lower.starts_with("list-models")
        || lower.starts_with("list models")
    {
        Command::Models
    } else if matches!(
        lower.trim_end_matches(['?', '.', '!']),
        "voices" | "voice" | "list voices"
    ) {
        Command::Voices
    } else if let Some(name) = strip_command_prefix(&lower, cleaned, "voice ")
        .map(|n| n.trim_end_matches(['.', '!']).to_lowercase())
        .filter(|n| n == "auto" || n == "default" || voice::find(n).is_some())
    {
        Command::Voice(name)
    } else if lower == "stay" || lower == "join" {
        Command::Stay
    } else if lower == "shut" || lower == "leave" || lower == "stop" {
        Command::Shut
    } else if matches!(
        lower.trim_start_matches('/').trim_end_matches(['.', '!']),
        "reset" | "forget" | "clear" | "new chat" | "start over" | "forget everything"
    ) {
        Command::Reset
    } else if matches!(
        lower.as_str(),
        "connection" | "connections" | "connection list" | "connections list" | "list connections"
    ) {
        Command::Connection(None)
    } else if let Some(arg) = strip_command_prefix(&lower, cleaned, "connection ")
        .or_else(|| strip_command_prefix(&lower, cleaned, "connections "))
    {
        Command::Connection(Some(arg))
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
    chat: &str,
    start_quote: &signal::Quote,
    archive: &Archive,
    max_depth: usize,
) -> Vec<String> {
    let mut chain = Vec::new();

    // Start: try to get the quoted message from archive (has full sender info)
    // If not in archive, fall back to the quote's embedded text
    let mut current_id = start_quote.id;
    if current_id != 0 {
        if let Some(msg) = archive.get(chat, current_id) {
            let name = sender_label(msg);
            chain.push(format!("{}: {}", name, msg.text));
            current_id = msg.quote.as_ref().map(|q| q.id).unwrap_or(0);
        } else {
            // Not in archive — use quote's embedded data
            let name = person_name(Some(&start_quote.author));
            chain.push(format!("{}: {}", name, start_quote.text));
            current_id = 0;
        }
    } else {
        let name = person_name(Some(&start_quote.author));
        chain.push(format!("{}: {}", name, start_quote.text));
    }

    // Follow the chain backwards through the archive
    for _ in 0..max_depth {
        if current_id == 0 {
            break;
        }
        if let Some(parent_msg) = archive.get(chat, current_id) {
            let name = sender_label(parent_msg);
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
/// The letter of a connection's nth model: a, b, c.
fn model_letter(i: usize) -> char {
    (b'a' + (i.min(25)) as u8) as char
}

/// "Cloud (2) · b kimi", or the bare name when it belongs to no connection.
fn model_label(model: &str) -> String {
    for (i, c) in webui::connections().iter().enumerate() {
        if let Some(j) = c.models.iter().position(|m| m == model) {
            return format!("{} ({}) · {} {}", c.name, i + 1, model_letter(j), model);
        }
    }
    model.to_string()
}

/// Which connection a chat uses and which model answered last.
fn state_line(raw: Option<&str>, default: &str) -> String {
    let choice = webui::Choice::parse(raw);
    let using = match choice.pinned() {
        Some(c) => format!("Connection: {} ({})", c.name, choice.connection),
        None => "Connection: automatic".to_string(),
    };
    let models = webui::chat_models(raw, default);
    let first = webui::model_list(&models).first().map(|m| m.to_string());
    let answered = match webui::last_answer(&models) {
        Some(last) => Some(format!("last answered by: {}", model_label(&last))),
        None => first.map(|m| format!("next: {}", model_label(&m))),
    };
    match answered {
        Some(a) => format!("{} · {}", using, a),
        None => using,
    }
}

fn connections_text(raw: Option<&str>, default: &str, prefix: &str) -> String {
    let list = webui::connections();
    if list.is_empty() {
        return "No connections are configured (see CONNECTIONS).".to_string();
    }
    let choice = webui::Choice::parse(raw);
    let mut out = String::from("**Connections:**\n\n");
    out.push_str(&format!(
        "0. Automatic: the priority list{}\n",
        if choice.pinned().is_none() {
            " _(picked)_"
        } else {
            ""
        }
    ));
    for (i, c) in list.iter().enumerate() {
        out.push_str(&format!(
            "{}. {}{}\n",
            i + 1,
            c.name,
            if choice.connection == i + 1 {
                " _(picked)_"
            } else {
                ""
            }
        ));
        for (j, m) in c.models.iter().enumerate() {
            let note = if webui::recently_failed(m) {
                " _(not answering just now)_"
            } else {
                ""
            };
            let on = if choice.connection == i + 1 && choice.model.as_deref() == Some(m.as_str()) {
                " _(picked)_"
            } else {
                ""
            };
            out.push_str(&format!("    {}) {}{}{}\n", model_letter(j), m, on, note));
        }
    }
    out.push_str(&format!(
        "\n_{}_\n_Pick: *{}connection <number>* (0 = automatic), then *{}use a*, *b*, ... A picked connection stays, and I never move to another one by myself._",
        state_line(raw, default),
        prefix,
        prefix
    ));
    out
}

/// "2" or "auto" to a connection number, out of `count` configured.
fn pick_connection(arg: &str, count: usize) -> Result<usize, String> {
    let a = arg.trim().to_lowercase();
    if a == "auto" || a == "automatic" || a == "0" {
        return Ok(0);
    }
    if count == 0 {
        return Err("No connections are configured (see CONNECTIONS).".to_string());
    }
    match a.parse::<usize>() {
        Ok(n) if (1..=count).contains(&n) => Ok(n),
        _ => Err(format!("Pick a number from 1 to {}, or *auto*.", count)),
    }
}

/// Appended to "couldn't answer" messages when the chat is tied to one connection.
fn failure_hint(raw: Option<&str>) -> String {
    match webui::Choice::parse(raw).pinned() {
        Some(c) => format!(
            " You picked *{}*; it may be offline or busy. *connection auto* lets me use the others.",
            c.name
        ),
        None => String::new(),
    }
}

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

/// Fire a typing indicator (fire-and-forget — failures are logged but never block).
fn send_typing(_config: &config::Config, recipient: &str) {
    signal::typing(recipient, false);
}

fn send_id_for<'a>(groups: &'a [signal::Group], id: &'a str) -> &'a str {
    find_group(groups, id).map(|g| g.id.as_str()).unwrap_or(id)
}

/// Settings key marking a group's stay mode, so a restart doesn't end it.
fn stay_key(chat: &str) -> String {
    format!("stay:{}", chat)
}

fn find_group<'a>(groups: &'a [signal::Group], msg_group_id: &str) -> Option<&'a signal::Group> {
    groups.iter().find(|g| g.id == msg_group_id)
}

fn fetch_groups_with_retry() -> Vec<signal::Group> {
    for attempt in 1..=5 {
        match signal::list_groups() {
            Ok(groups) if !groups.is_empty() => return groups,
            Ok(_) => eprintln!("Group fetch attempt {}/5: no groups found yet", attempt),
            Err(e) => eprintln!("Group fetch attempt {}/5 failed: {}", attempt, e),
        }
        if attempt < 5 {
            println!("Retrying in 10 seconds...");
            thread::sleep(Duration::from_secs(10));
        }
    }
    // Keep running: DMs work without groups, and the group list is refreshed periodically
    eprintln!("No groups found after 5 attempts; continuing without groups for now.");
    Vec::new()
}

fn summarize_and_send(
    config: &config::Config,
    group_id: &str,
    group_name: &str,
    messages: &[signal::Message],
    model: &str,
    system_prompt: &str,
    archive: &Archive,
) {
    if messages.is_empty() {
        return;
    }

    println!(
        "Summarizing {} message(s) with model '{}'",
        messages.len(),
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
            eprintln!("Summarization failed: {}", e);
            return;
        }
    };

    let formatted = format!(
        "**Chat Summary**\n\n{}\n\n_({} messages summarized)_",
        summary,
        messages.len()
    );

    match signal::send_message(group_id, &formatted) {
        Ok(()) => println!("Summary sent"),
        Err(e) => eprintln!("Failed to send summary: {}", e),
    }
}

fn handle_search(
    config: &config::Config,
    group_id: &str,
    query: &str,
    model: &str,
    system_prompt: &str,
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
            let _ = signal::send_message(group_id, &format!("Search failed: {}", e));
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
        system_prompt,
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

    let _ = signal::send_message(group_id, &message);
}

fn handle_imagine(config: &config::Config, group_id: &str, prompt: &str) {
    // Notify that we're generating
    let _ = signal::send_message(group_id, &format!("Generating image: _{}_...", prompt));

    // Generate via Open WebUI → ComfyUI
    let image_url = match webui::generate_image(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        prompt,
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("Image generation failed: {}", e);
            let _ = signal::send_message(group_id, &format!("Image generation failed: {}", e));
            return;
        }
    };

    // Download the image, then delete Open WebUI's copy
    let downloaded = webui::download_image(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        &image_url,
    );
    webui::delete_generated_image(
        &config.webui_host,
        config.webui_port,
        &config.webui_api_key,
        &image_url,
    );
    let image_data = match downloaded {
        Ok(data) => data,
        Err(e) => {
            eprintln!("Image download failed: {}", e);
            let _ = signal::send_message(
                group_id,
                &format!("Generated but failed to download image: {}", e),
            );
            return;
        }
    };

    // Send as attachment
    match signal::send_image(group_id, prompt, &image_data) {
        Ok(()) => println!("Image sent"),
        Err(e) => eprintln!("Failed to send image: {}", e),
    }
}

fn handle_fact_check(
    config: &config::Config,
    group_id: &str,
    chain: &[String],
    model: &str,
    system_prompt: &str,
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
        system_prompt,
        &prompt,
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Fact-check LLM failed: {}", e);
            let _ = signal::send_message(group_id, &format!("Fact-check failed: {}", e));
            return;
        }
    };

    let message = format!(
        "**Fact Check** _({} messages in thread)_\n\n{}",
        chain.len(),
        analysis
    );

    let _ = signal::send_message(group_id, &message);
}

fn format_transcript(messages: &[signal::Message], archive: &Archive) -> String {
    let mut lines = Vec::with_capacity(messages.len());
    for msg in messages {
        let time = scheduler::format_timestamp(msg.timestamp);
        let name = sender_label(msg);

        // If this message is a reply, show what it's replying to
        if let Some(quote) = &msg.quote {
            // Try to get the quoted author's display name from archive
            let quoted_name = if quote.id != 0 {
                match archive.get(&chat_of(msg), quote.id) {
                    Some(m) => sender_label(m),
                    None => person_name(Some(&quote.author)),
                }
            } else {
                person_name(Some(&quote.author))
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
mod answer_tests {
    use super::{is_emoji, parse_answer};

    fn msg(ts: i64) -> crate::signal::Message {
        crate::signal::Message {
            timestamp: ts,
            ..Default::default()
        }
    }

    #[test]
    fn test_model_picks_the_message_to_reply_to() {
        let c = [msg(1), msg(2), msg(3)];
        let a = parse_answer("[reply #2] good point", &c);
        assert_eq!(a.reply_to.map(|m| m.timestamp), Some(2));
        assert_eq!(a.text, "good point");
        let a = parse_answer("  [reply 3]hi", &c);
        assert_eq!(a.reply_to.map(|m| m.timestamp), Some(3));
        assert_eq!(a.text, "hi");
        // Out of range or garbage: the default target, marker still gone
        for bad in ["[reply #9] x", "[reply #0] x"] {
            let a = parse_answer(bad, &c);
            assert!(a.reply_to.is_none());
            assert_eq!(a.text, "x");
        }
    }

    #[test]
    fn test_reactions() {
        let c = [msg(1), msg(2)];
        let a = parse_answer("[react #1 😂] [react 👍🏽]", &c);
        assert_eq!(a.text, "", "reaction-only answer");
        assert_eq!(a.reactions.len(), 2);
        assert_eq!(a.reactions[0].0.map(|m| m.timestamp), Some(1));
        assert_eq!(a.reactions[0].1, "😂");
        assert!(a.reactions[1].0.is_none());
        let a = parse_answer("lol [react #2 🇨🇿] nice", &c);
        assert_eq!(a.text, "lol nice");
        assert_eq!(a.reactions[0].1, "🇨🇿");
        // Not an emoji: dropped, and the marker still never reaches the chat
        let a = parse_answer("[react #1 haha] ok", &c);
        assert!(a.reactions.is_empty());
        assert_eq!(a.text, "ok");
        assert!(is_emoji("👨‍👩‍👧") && is_emoji("❤️") && !is_emoji(":)") && !is_emoji(""));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_pick_connection() {
        assert_eq!(pick_connection("auto", 2), Ok(0));
        assert_eq!(pick_connection(" 0 ", 0), Ok(0));
        assert_eq!(pick_connection("2", 2), Ok(2));
        assert!(pick_connection("3", 2).unwrap_err().contains("1 to 2"));
        assert!(pick_connection("x", 2).is_err());
        assert!(pick_connection("1", 0)
            .unwrap_err()
            .contains("No connections"));
        assert_eq!(model_letter(0), 'a');
        assert_eq!(model_letter(2), 'c');
    }

    #[test]
    fn test_command_lines() {
        let known = vec![("Helperbot".to_string(), "u1".to_string())];
        let text =
            "I understand now. Let me try again with the correct format:\n\n@Helperbot /usage";
        assert_eq!(
            super::command_lines(text, &known),
            vec!["@Helperbot /usage"]
        );
        assert_eq!(
            super::command_lines("`@Helperbot /help`", &known),
            vec!["@Helperbot /help"]
        );
        assert!(super::command_lines("@Helperbot how are you?", &known).is_empty());
        assert!(super::command_lines("use /help, @Helperbot", &known).is_empty());
        assert!(super::command_lines("@Someone /help", &known).is_empty());
    }

    #[test]
    fn test_card_upload_candidates() {
        let a = |ct: &str, name: Option<&str>| signal::Attachment {
            id: "x".into(),
            content_type: ct.into(),
            filename: name.map(String::from),
            size: 1,
            voice_note: false,
        };
        assert!(is_card_upload(&a("image/jpeg", None)));
        assert!(is_card_upload(&a(
            "application/octet-stream",
            Some("World_RP.card")
        )));
        assert!(is_card_upload(&a(
            "application/octet-stream",
            Some("iris.json")
        )));
        assert!(is_card_upload(&a("application/json", None)));
        assert!(!is_card_upload(&a("application/pdf", Some("report.pdf"))));
        assert!(!is_card_upload(&a("audio/aac", None)));
        assert!(is_audio(&a("audio/aac", None)));
        assert!(is_audio(&a(
            "application/octet-stream",
            Some("Track 01.FLAC")
        )));
        assert!(!is_audio(&a("image/png", Some("cover.png"))));
    }

    #[test]
    fn test_character_commands() {
        assert!(matches!(
            extract_command("\u{FFFC} list characters", &None),
            Command::ListCharacters
        ));
        assert!(matches!(
            extract_command("characters", &None),
            Command::ListCharacters
        ));
        assert!(matches!(
            extract_command("persona", &None),
            Command::Persona(None)
        ));
        assert!(
            matches!(extract_command("persona 2", &None), Command::Persona(Some(ref a)) if a == "2")
        );
        assert!(
            matches!(extract_command("Persona Iris", &None), Command::Persona(Some(ref a)) if a == "Iris")
        );
        assert!(
            matches!(extract_command("remove character 3", &None), Command::RemoveCharacter(Some(ref a)) if a == "3")
        );
        assert!(matches!(
            extract_command("remove characters", &None),
            Command::RemoveCharacter(None)
        ));
        assert!(matches!(
            extract_command("personality test", &None),
            Command::Unknown
        ));
    }

    #[test]
    fn test_dm_bursts_keep_all_context_and_quote_candidates() {
        let message = |sender: &str, text: &str, timestamp: i64| crate::signal::Message {
            sender: sender.to_string(),
            text: text.to_string(),
            timestamp,
            ..Default::default()
        };
        let mut bursts = Vec::new();
        super::push_dm_burst(
            &mut bursts,
            "a".into(),
            "one".into(),
            message("a", "one", 1),
        );
        super::push_dm_burst(
            &mut bursts,
            "b".into(),
            "other".into(),
            message("b", "other", 2),
        );
        super::push_dm_burst(
            &mut bursts,
            "a".into(),
            "two".into(),
            message("a", "two", 3),
        );
        super::push_dm_burst(
            &mut bursts,
            "a".into(),
            "three".into(),
            message("a", "three", 4),
        );
        assert_eq!(bursts.len(), 2);
        assert_eq!(bursts[0].1, "#1 one\n#2 two\n#3 three");
        assert_eq!(bursts[0].2.len(), 3);
        assert_eq!(bursts[0].2.last().unwrap().timestamp, 4);
        assert!(super::newer_dm_for(&bursts[0].2, "a"));
        assert!(!super::newer_dm_for(&bursts[0].2, "b"));
    }

    #[test]
    fn test_unsent_dm_answer_is_revised_with_the_whole_new_burst() {
        let prompt = super::dm_burst_prompt("first correction\nfinal correction", true);
        assert!(prompt.starts_with("first correction\nfinal correction"));
        assert!(prompt.contains("unsent draft"));
        assert!(prompt.contains("whole conversation"));
        assert!(prompt.contains("only one answer"));
        assert_eq!(super::dm_burst_prompt("unchanged", false), "unchanged");
    }

    #[test]
    fn test_push_user_line_merges_consecutive_lines() {
        let mut log = Vec::new();
        push_user_line(&mut log, "A: hi");
        push_user_line(&mut log, "B: yo");
        log.push(memory::ChatMessage::new("assistant", "hey"));
        push_user_line(&mut log, "A: sup");
        let roles: Vec<&str> = log.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        assert_eq!(log[0].content, "A: hi\nB: yo");
    }

    #[test]
    fn test_file_slug() {
        assert_eq!(file_slug("Iris Moreau!"), "iris-moreau");
        assert_eq!(file_slug("日本"), "character");
    }

    #[test]
    fn test_reply_budget_caps_per_window() {
        let mut b = ReplyBudget::new(3, 60);
        assert!(b.allow("g", 100));
        assert!(b.allow("g", 101));
        assert!(b.allow("g", 102));
        assert!(!b.allow("g", 103));
        assert!(b.allow("other", 103));
        assert!(b.allow("g", 161));
    }

    #[test]
    fn test_display_text_names_mentions() {
        let mut msg = make_msg("Bob", "\u{FFFC} what is \u{FFFC} like? ", 1);
        msg.mentions = vec![
            signal::Mention {
                name: "Crawly".into(),
                uuid: "bot".into(),
            },
            signal::Mention {
                name: "Carol".into(),
                uuid: "c".into(),
            },
        ];
        assert_eq!(display_text(&msg), "@Crawly what is @Carol like?");
    }

    #[test]
    fn test_display_text_never_shows_numbers() {
        let mut msg = make_msg("+15550001111", "\u{FFFC} entertain \u{FFFC}", 1);
        msg.sender_name = Some("+15550001111".into());
        msg.mentions = vec![
            signal::Mention {
                name: "+15550002222".into(),
                uuid: "00000000-0000-0000-0000-000000000001".into(),
            },
            signal::Mention {
                name: "Cat".into(),
                uuid: "c".into(),
            },
        ];
        assert_eq!(display_text(&msg), "@someone entertain @Cat");
        let mut known = vec![("Dana".to_string(), msg.mentions[0].uuid.clone())];
        let mut named = msg.clone();
        name_mentions(&mut known, &mut named, "bot");
        assert_eq!(display_text(&named), "@Dana entertain @Cat");
        // Nobody knows the name: an alias, which is then taggable
        let mut known = Vec::new();
        let mut aliased = msg.clone();
        aliased.sender_uuid = Some("00000000-0000-0000-0000-000000000002".into());
        name_mentions(&mut known, &mut aliased, "bot");
        assert_eq!(display_text(&aliased), "@Member1 entertain @Cat");
        assert_eq!(aliased.sender_name.as_deref(), Some("Member2"));
        assert!(known
            .iter()
            .any(|(n, u)| n == "Member1" && u.ends_with("0001")));
        let mut again = msg.clone();
        name_mentions(&mut known, &mut again, "bot");
        assert_eq!(
            display_text(&again),
            "@Member1 entertain @Cat",
            "aliases are stable"
        );
        assert_eq!(sender_label(&msg), "Someone");
        assert_eq!(
            person_name(Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")),
            "Someone"
        );
        assert_eq!(person_name(Some("Adam H.")), "Adam H.");
        assert_eq!(person_name(Some("Agent 007")), "Agent 007");
    }

    #[test]
    fn test_learn_people_skips_bot_and_updates_names() {
        let mut known = Vec::new();
        let mut msg = make_msg("Bob", "hi", 1);
        msg.sender_uuid = Some("j".into());
        msg.mentions = vec![signal::Mention {
            name: "Crawly".into(),
            uuid: "bot".into(),
        }];
        learn_people(&mut known, &msg, "bot");
        msg.sender_name = Some("Bob S".into());
        learn_people(&mut known, &msg, "bot");
        assert_eq!(known, vec![("Bob S".to_string(), "j".to_string())]);
    }

    #[test]
    fn test_untagged_text_is_unknown_command() {
        assert!(matches!(
            extract_command("\u{FFFC} what would you describe \u{FFFC} like?", &None),
            Command::Unknown
        ));
    }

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
            sender_uuid: None,
            mentions: Vec::new(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            voice_note: false,
            sticker: None,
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
            sender_uuid: None,
            mentions: Vec::new(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            voice_note: false,
            sticker: None,
        }
    }

    // ── extract_command tests ──

    #[test]
    fn test_cmd_help() {
        assert!(matches!(extract_command("help", &None), Command::Help));
        assert!(matches!(extract_command("  help  ", &None), Command::Help));
        for reset in [
            "reset",
            "/reset",
            "\u{FFFC} /reset",
            "Forget everything!",
            "new chat",
        ] {
            assert!(
                matches!(extract_command(reset, &None), Command::Reset),
                "{}",
                reset
            );
        }
        assert!(matches!(
            extract_command("reset my router", &None),
            Command::Unknown
        ));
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
        assert!(matches!(extract_command("voices", &None), Command::Voices));
        assert!(matches!(extract_command("voice?", &None), Command::Voices));
        assert!(matches!(extract_command("voice Luna", &None), Command::Voice(v) if v == "luna"));
        assert!(matches!(extract_command("voice auto", &None), Command::Voice(v) if v == "auto"));
        // Talking about voice messages is just talking
        assert!(matches!(
            extract_command("voice messages are cool", &None),
            Command::Unknown
        ));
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
        let archive = Archive::default();
        let quote = signal::Quote {
            id: 0,
            text: "Original claim".to_string(),
            author: "Alice".to_string(),
        };

        let chain = build_reply_chain("group.test", &quote, &archive, 50);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], "Alice: Original claim");
    }

    #[test]
    fn test_reply_chain_two_deep() {
        let mut archive = Archive::default();

        // Alice sends "First message" at ts=1000
        archive.add(make_msg("Alice", "First message", 1000));

        // Bob replies to Alice. Signal quote = {id: 1000, author: "Alice", text: "First message"}
        let quote = signal::Quote {
            id: 1000,
            text: "First message".to_string(),
            author: "Alice".to_string(),
        };

        let chain = build_reply_chain("group.test", &quote, &archive, 50);
        // Only 1 entry — the quoted message from archive (no parent beyond it)
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], "Alice: First message");
    }

    #[test]
    fn test_reply_chain_three_deep() {
        let mut archive = Archive::default();

        // Alice: "Root message" at ts=1000
        archive.add(make_msg("Alice", "Root message", 1000));

        // Bob replies to Alice at ts=2000
        archive.add(make_reply(
            "Bob",
            "Reply to Alice",
            2000,
            1000,
            "Alice",
            "Root message",
        ));

        // Charlie replies to Bob. Signal quote = {id: 2000, author: "Bob", text: "Reply to Alice"}
        let quote = signal::Quote {
            id: 2000,
            text: "Reply to Alice".to_string(),
            author: "Bob".to_string(),
        };

        let chain = build_reply_chain("group.test", &quote, &archive, 50);
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0], "Alice: Root message"); // followed from Bob's quote
        assert_eq!(chain[1], "Bob: Reply to Alice"); // the quoted message itself
    }

    #[test]
    fn test_reply_chain_respects_max_depth() {
        let mut archive = Archive::default();

        // Build a chain of 10 messages
        archive.add(make_msg("User", "Msg 1", 1000));
        for i in 1..10 {
            let ts = 1000 + i * 1000;
            let prev_ts = ts - 1000;
            archive.add(make_reply(
                "User",
                &format!("Msg {}", i + 1),
                ts,
                prev_ts,
                "User",
                &format!("Msg {}", i),
            ));
        }

        let quote = signal::Quote {
            id: 10000,
            text: "Msg 11".to_string(),
            author: "User".to_string(),
        };

        // Limit to 3
        let chain = build_reply_chain("group.test", &quote, &archive, 3);
        assert!(chain.len() <= 4); // quote itself + max 3 parents
    }

    #[test]
    fn test_reply_chain_missing_parent_stops() {
        let archive = Archive::default();

        // Quote references a message not in archive
        let quote = signal::Quote {
            id: 99999,
            text: "Reply to unknown".to_string(),
            author: "Bob".to_string(),
        };

        let chain = build_reply_chain("group.test", &quote, &archive, 50);
        // Should still have the quote itself
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0], "Bob: Reply to unknown");
    }

    // ── format_transcript tests ──

    #[test]
    fn test_transcript_basic() {
        let archive = Archive::default();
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
        let mut archive = Archive::default();
        let original = make_msg("Alice", "I think Rust is great", 1000);
        archive.add(original);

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
        let archive = Archive::default();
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
        let mut archive = Archive::default();
        let mut original = make_msg("uuid-1234", "Original", 1000);
        original.sender_name = Some("Alice".to_string());
        archive.add(original);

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

    fn test_config() -> config::Config {
        config::Config {
            signal_cli: rpc::Endpoint::Tcp("localhost:7583".to_string()),
            bot_uuid: String::new(),
            webui_host: "localhost".to_string(),
            webui_port: 3000,
            webui_api_key: "test".to_string(),
            state_key: "test".to_string(),
            require_zdr: true,
            model: "test".to_string(),
            call_model: String::new(),
            connections: String::new(),
            signal_phone: "+1234567890".to_string(),
            bot_name: "TestBot".to_string(),
            schedule: config::Schedule::Weekly,
            dm_allow: vec!["*".to_string()],
            admins: Vec::new(),
            attachments_dir: "/nonexistent".to_string(),
            read_receipts: true,
            store_path: "/nonexistent/state.enc".to_string(),
            group_refresh_interval: 300,
            image_api_url: String::new(),
            image_api_key: String::new(),
            image_model: "z-image-turbo".to_string(),
            image_models: Vec::new(),
            mcp_config: "/nonexistent/mcp.json".to_string(),
            vision_model: String::new(),
            audio_model: String::new(),
            song_api_url: String::new(),
            song_api_key: String::new(),
            song_models: Vec::new(),
            speech: voice::Settings {
                api_url: String::new(),
                api_key: String::new(),
                stt_model: String::new(),
                tts_voice: String::new(),
            },
            calls: false,
            summary_prompt: "summary".to_string(),
            scheduled_summary_prompt: "scheduled".to_string(),
            dm_prompt: "dm".to_string(),
            search_prompt: "search".to_string(),
            fact_check_prompt: "fact_check".to_string(),
        }
    }

    #[test]
    fn test_reply_carries_the_quoted_message() {
        let mut msg = make_msg("Adam", "\u{FFFC} odpověz", 5);
        msg.quote = Some(signal::Quote {
            id: 1,
            text: "\u{FFFC} porovnej https://auto.bazos.cz/x".into(),
            author: "+15550001111".into(),
        });
        let t = text_with_quote(&msg, &Archive::default());
        assert!(
            t.contains("This is a reply to:\nSomeone: @someone porovnej https://auto.bazos.cz/x"),
            "{}",
            t
        );
        assert!(!t.contains("1555"));
    }

    impl Archive {
        fn add(&mut self, msg: signal::Message) {
            self.insert(&chat_of(&msg), msg);
        }
    }

    #[test]
    fn test_quotes_never_reach_another_chat() {
        let mut archive = Archive::default();
        let mut secret = make_msg("Eve", "DM secret", 7);
        secret.group_id = None;
        archive.add(secret);
        let mut other = make_msg("Mallory", "other group", 8);
        other.group_id = Some("group.other".into());
        archive.add(other);
        for id in [7, 8] {
            let mut msg = make_msg("Bob", "\u{FFFC} what's this?", 9);
            msg.quote = Some(signal::Quote {
                id,
                text: "forged".into(),
                author: "x".into(),
            });
            let t = text_with_quote(&msg, &archive);
            assert!(!t.contains("secret") && !t.contains("other group"), "{}", t);
            assert!(t.contains("forged"));
            let q = msg.quote.clone().unwrap();
            assert_eq!(
                build_reply_chain("group.test", &q, &archive, 50),
                vec!["x: forged"]
            );
        }
    }

    #[test]
    fn test_reply_chain_is_followed_through_the_archive() {
        let mut archive = Archive::default();
        archive.add(make_msg("Alice", "links: https://a.cz", 1));
        let mut bot = make_msg("Crawly", "The Saab is the better buy.", 2);
        bot.quote = Some(signal::Quote {
            id: 1,
            text: "links".into(),
            author: "Alice".into(),
        });
        archive.add(bot);
        let mut msg = make_msg("Bob", "\u{FFFC} why?", 3);
        msg.quote = Some(signal::Quote {
            id: 2,
            text: "The Saab".into(),
            author: "Crawly".into(),
        });
        let t = text_with_quote(&msg, &archive);
        assert!(t.contains("thread of 2 messages, oldest first:\nAlice: links: https://a.cz\nCrawly: The Saab is the better buy."), "{}", t);
    }

    #[test]
    fn test_card_intent_from_file_name_or_words() {
        let a = |name: &str| signal::Attachment {
            id: "x".into(),
            content_type: "image/png".into(),
            filename: Some(name.into()),
            size: 1,
            voice_note: false,
        };
        assert!(wants_card(&a("World_RP.card"), ""));
        assert!(wants_card(&a("iris.json"), ""));
        assert!(wants_card(&a("2b_character.png"), ""));
        assert!(wants_card(&a("IMG_2041.png"), "add this character"));
        assert!(!wants_card(&a("IMG_2041.jpg"), "what's in this photo?"));
        assert!(!wants_card(&a("screenshot.png"), ""));
    }

    #[test]
    fn test_persona_knows_it_is_the_bot() {
        let note = persona_tools_note("2B", "Crawly");
        assert!(note.contains("a message to @Crawly is a message to you"));
        assert!(note.contains("use the tools yourself"));
    }

    #[test]
    fn test_dm_allow() {
        let mut config = test_config();
        let mut msg = make_msg("Alice", "hi", 1);
        msg.sender = "+15550002222".to_string();
        msg.sender_uuid = Some("00000000-0000-0000-0000-0000000000aa".to_string());
        assert!(dm_allowed(&config, &msg), "the default lets anyone DM");
        config.dm_allow = vec!["+15550003333".to_string()];
        assert!(!dm_allowed(&config, &msg));
        config.dm_allow = vec!["00000000-0000-0000-0000-0000000000AA".to_string()];
        assert!(dm_allowed(&config, &msg), "a UUID entry matches too");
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
            sender_uuid: None,
            mentions: Vec::new(),
            attachments: Vec::new(),
            reactions: Vec::new(),
            voice_note: false,
            sticker: None,
        };
        assert!(msg.group_id.is_none()); // DM
    }

    #[test]
    fn test_message_with_group_id_is_group() {
        let msg = make_msg("Alice", "hello", 1000);
        assert!(msg.group_id.is_some()); // Group
    }
}
