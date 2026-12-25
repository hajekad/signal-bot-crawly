use std::env;

pub fn compact_groups() -> bool {
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        env::var("CRAWLY_COMPACT_PROMPT").is_ok_and(|s| s == "1" || s.eq_ignore_ascii_case("true"))
    });
    *ENABLED
}

#[derive(Clone)]
pub struct Config {
    pub telegram: bool,
    /// The signal-cli daemon's JSON-RPC endpoint.
    pub signal_cli: crate::rpc::Endpoint,
    /// The bot account's UUID, for mentions that carry no number.
    pub bot_uuid: String,
    pub webui_host: String,
    pub webui_port: u16,
    pub webui_api_key: String,
    /// Encrypts the state store and character cards (BOT_STATE_KEY; the API key if unset)
    pub state_key: String,
    /// Ask the provider router for zero data retention on every request (REQUIRE_ZDR, default on)
    pub require_zdr: bool,
    pub model: String,
    /// Models for calls instead of the chat's, e.g. without a slow thinking model (CALL_MODEL)
    pub call_model: String,
    /// Who may make a persona from how someone writes in a chat (MIMIC, default everyone)
    pub mimic: crate::mimic::Mode,
    pub connections: String,
    pub signal_phone: String,
    pub bot_name: String,
    pub schedule: Schedule,
    pub summary_prompt: String,
    /// Who may DM the bot: numbers or UUIDs, or "*" for anyone (the default).
    pub dm_allow: Vec<String>,
    /// "*" for everyone by default, or explicit owner DMs.
    pub admins: Vec<String>,
    /// signal-cli's attachment directory, where received files are deleted after use.
    pub attachments_dir: String,
    pub read_receipts: bool,
    /// Encrypted state file (per-group model choices).
    pub store_path: String,
    pub group_refresh_interval: u64,
    /// OpenAI-compatible image API the agent's generate_image uses (Open WebUI's engine if empty)
    pub image_api_url: String,
    pub image_api_key: String,
    pub image_model: String,
    /// Image models the agent may pick from (all the API offers when empty)
    pub image_models: Vec<String>,
    /// Local MCP servers in the standard `mcpServers` JSON format
    pub mcp_config: String,
    /// Vision model that checks generated images (VISION_MODEL; "none" turns it off)
    pub vision_model: String,
    /// Model that listens to audio people send (AUDIO_MODEL; "none" turns it off)
    pub audio_model: String,
    /// Cloudflare AI endpoint and token for generate_song (zero data retention); off without them
    pub song_api_url: String,
    pub song_api_key: String,
    /// Music models in order: the first that makes the song wins (SONG_MODELS, comma separated)
    pub song_models: Vec<String>,
    /// Speech (voice-message replies, calls) on OpenRouter with zero data retention; off
    /// without a key (OPENROUTER_API_KEY)
    pub speech: crate::voice::Settings,
    /// Answer Signal calls (CALLS, default on when speech is)
    pub calls: bool,
    pub scheduled_summary_prompt: String,
    pub dm_prompt: String,
    pub search_prompt: String,
    pub fact_check_prompt: String,
}

#[derive(Debug, Clone, Copy)]
pub enum Schedule {
    Daily,
    Weekly,
    Monthly,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        for gone in ["SIGNAL_API_URL", "POLL_INTERVAL"] {
            if env::var(gone).is_ok() {
                eprintln!(
                    "Warning: {} is ignored; the bot now talks to a signal-cli daemon \
                     (SIGNAL_CLI_SOCKET or SIGNAL_CLI_TCP)",
                    gone
                );
            }
        }
        let telegram = match env::var("BOT_CHANNEL").as_deref() {
            Ok("signal") | Err(env::VarError::NotPresent) => false,
            Ok("telegram") => true,
            _ => return Err("BOT_CHANNEL must be signal or telegram".into()),
        };
        let signal_cli = match (env::var("SIGNAL_CLI_TCP"), env::var("SIGNAL_CLI_SOCKET")) {
            _ if telegram => crate::rpc::Endpoint::Unix(String::new()),
            (Ok(addr), _) if !addr.is_empty() => crate::rpc::Endpoint::Tcp(addr),
            (_, Ok(path)) if !path.is_empty() => crate::rpc::Endpoint::Unix(path),
            _ => {
                let runtime = env::var("XDG_RUNTIME_DIR").map_err(|_| {
                    "set SIGNAL_CLI_SOCKET or SIGNAL_CLI_TCP (no XDG_RUNTIME_DIR for the default socket)"
                        .to_string()
                })?;
                crate::rpc::Endpoint::Unix(format!("{}/signal-cli/socket", runtime))
            }
        };
        let bot_uuid = env::var("BOT_UUID").unwrap_or_default();
        let mut dm_allow: Vec<String> = env::var("DM_ALLOW")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !telegram && dm_allow.is_empty() {
            dm_allow.push("*".to_string());
        }
        let admins: Vec<String> = env::var("BOT_ADMINS")
            .unwrap_or_else(|_| if telegram { String::new() } else { "*".into() })
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let attachments_dir = env::var("SIGNAL_CLI_ATTACHMENTS")
            .ok()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| {
                let data = env::var("XDG_DATA_HOME").unwrap_or_else(|_| {
                    format!("{}/.local/share", env::var("HOME").unwrap_or_default())
                });
                format!("{}/signal-cli/attachments", data)
            });
        let read_receipts = match env::var("READ_RECEIPTS").as_deref() {
            Ok("false") | Ok("0") | Ok("no") => false,
            Ok("true") | Ok("1") | Ok("yes") | Err(_) => true,
            Ok(other) => return Err(format!("Invalid READ_RECEIPTS '{}': true or false", other)),
        };
        let store_path = env::var("BOT_STORE_PATH").unwrap_or_else(|_| {
            let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            format!("{}/.config/signal-bot-crawly/state.enc", home)
        });
        let image_api_url = env::var("IMAGE_API_URL")
            .unwrap_or_default()
            .trim()
            .to_string();
        let image_api_key = env::var("IMAGE_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        let image_model = env::var("IMAGE_MODEL")
            .ok()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "z-image-turbo".to_string());
        let image_models: Vec<String> = env::var("IMAGE_MODELS")
            .unwrap_or_default()
            .split(',')
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
        let vision_model = match env::var("VISION_MODEL") {
            Ok(m) if m.trim().eq_ignore_ascii_case("none") => String::new(),
            Ok(m) if !m.trim().is_empty() => m.trim().to_string(),
            _ => "moonshotai/kimi-k3.1-pro".to_string(),
        };
        let audio_model = match env::var("AUDIO_MODEL") {
            Ok(m) if m.trim().eq_ignore_ascii_case("none") => String::new(),
            Ok(m) if !m.trim().is_empty() => m.trim().to_string(),
            _ => "xiaomi/mimo-v2.6-pro".to_string(),
        };
        let var = |name: &str| {
            env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        // Songs: a model-run endpoint taking {"model", "input"}. The CLOUDFLARE_* names are
        // the older way to set it.
        let song_api_url = var("SONG_API_URL")
            .or_else(|| {
                var("CLOUDFLARE_ACCOUNT_ID").map(|id| {
                    format!(
                        "https://api.cloudflare.com/client/v4/accounts/{}/ai/run",
                        id
                    )
                })
            })
            .unwrap_or_default();
        let song_api_key = var("SONG_API_KEY")
            .or_else(|| var("CLOUDFLARE_API_TOKEN"))
            .unwrap_or_default();
        let mut song_models: Vec<String> = env::var("SONG_MODELS")
            .unwrap_or_default()
            .split(',')
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
        if song_models.is_empty() {
            song_models.push("google/lyria-3-pro".to_string());
        }
        let pick = |name: &str, default: &str| {
            env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        // Speech: an OpenAI-compatible audio API (/audio/transcriptions, /audio/speech).
        // OPENROUTER_API_KEY and OPENROUTER_URL are the older names.
        let legacy_speech_key = var("OPENROUTER_API_KEY");
        let speech_key = var("SPEECH_API_KEY")
            .or(legacy_speech_key.clone())
            .unwrap_or_default();
        let speech_url = var("SPEECH_API_URL")
            .or_else(|| var("OPENROUTER_URL"))
            .or_else(|| {
                legacy_speech_key
                    .as_ref()
                    .map(|_| "https://openrouter.ai/api/v1".to_string())
            })
            .unwrap_or_default();
        if !speech_key.is_empty() && speech_url.is_empty() {
            eprintln!("Warning: SPEECH_API_KEY is set without SPEECH_API_URL; speech is off");
        }
        let speech = crate::voice::Settings {
            api_url: speech_url.trim_end_matches('/').to_string(),
            api_key: if speech_url.is_empty() {
                String::new()
            } else {
                speech_key
            },
            stt_model: pick("STT_MODEL", "mistralai/voxtral-mini-transcribe-3-0"),
            tts_voice: pick("TTS_VOICE", "jessica"),
        };
        let calls = !speech.api_key.is_empty()
            && !matches!(
                env::var("CALLS")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "false" | "0" | "no" | "off"
            );
        let mcp_config = env::var("MCP_CONFIG").unwrap_or_else(|_| {
            let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            format!("{}/.config/signal-bot-crawly/mcp.json", home)
        });
        let webui_url =
            env::var("OPEN_WEBUI_URL").unwrap_or_else(|_| "http://open-webui:8080".to_string());

        let (webui_host, webui_port) = crate::http::parse_url(&webui_url)?;

        let webui_api_key = env::var("OPEN_WEBUI_API_KEY")
            .map_err(|_| "OPEN_WEBUI_API_KEY environment variable is required".to_string())?;

        // A dedicated key, so rotating the Open WebUI API key doesn't make stored cards unreadable
        let state_key = env::var("BOT_STATE_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .unwrap_or_else(|| webui_api_key.clone());

        let require_zdr = !matches!(
            env::var("REQUIRE_ZDR")
                .unwrap_or_default()
                .trim()
                .to_lowercase()
                .as_str(),
            "false" | "0" | "no" | "off"
        );

        let signal_phone = if telegram {
            String::new()
        } else {
            env::var("SIGNAL_PHONE_NUMBER")
                .map_err(|_| "SIGNAL_PHONE_NUMBER environment variable is required".to_string())?
        };

        let bot_name = env::var("BOT_NAME")
            .ok()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "Crawly".to_string());

        let schedule = match env::var("SCHEDULE")
            .unwrap_or_else(|_| "weekly".to_string())
            .to_lowercase()
            .as_str()
        {
            "daily" => Schedule::Daily,
            "weekly" => Schedule::Weekly,
            "monthly" => Schedule::Monthly,
            other => {
                return Err(format!(
                    "Invalid SCHEDULE '{}': must be daily, weekly, or monthly",
                    other
                ))
            }
        };

        let platform = if telegram { "Telegram" } else { "Signal" };
        let summary_prompt = env::var("SUMMARY_PROMPT").unwrap_or_else(|_| {
            "You are {bot_name}, a chat summarization assistant embedded in a {platform} group.\n\n\
             Role: Distill group chat transcripts into concise, scannable summaries that help members who missed the conversation catch up quickly. Each request is independent — you have no memory of previous summaries or conversations.\n\n\
             Tone: Neutral, professional, and concise. Do not editorialize or inject humor. Write as a factual observer, not a participant.\n\n\
             Output format:\n\
             - Use a short opening sentence stating the time span and overall theme if one is apparent.\n\
             - Use bullet points grouped by topic or thread when the conversation covers multiple subjects.\n\
             - Highlight decisions, action items, and unresolved questions with bold labels: **Decision:**, **Action:**, **Open question:**.\n\
             - Mention participants by name only when attribution matters (e.g., who owns an action item).\n\
             - End with a one-line count: \"_(N messages summarized)_\" — this is added automatically, do not add it yourself.\n\n\
             Constraints:\n\
             - Keep the summary under 300 words. Prefer shorter.\n\
             - Never fabricate information not present in the transcript.\n\
             - Omit greetings, small talk, emoji-only messages, and reactions unless they carry meaning.\n\
             - If the transcript is too short or trivial to summarize meaningfully, say so in one sentence instead of forcing structure.\n\
             - Do not include the raw timestamps from the transcript in your summary."
                .replace("{platform}", platform)
        });

        let scheduled_summary_prompt = env::var("SCHEDULED_SUMMARY_PROMPT").unwrap_or_else(|_| {
            "You are {bot_name}, a chat summarization assistant embedded in a {platform} group.\n\n\
             Role: Produce a comprehensive digest of all group messages over a longer period (days to weeks). This is a scheduled summary meant to bring absent members fully up to speed.\n\n\
             Tone: Neutral, professional, and thorough. Write as a factual observer.\n\n\
             Output format:\n\
             - Open with a one-line overview of the period and general activity level.\n\
             - Group content by topic or thread, using headings (bold text) for each topic.\n\
             - Within each topic, use bullet points for key points, decisions, and action items.\n\
             - Label important items: **Decision:**, **Action:**, **Open question:**, **Announcement:**.\n\
             - Mention participants by name when attribution matters.\n\
             - End with a one-line count: \"_(N messages summarized)_\" — this is added automatically, do not add it yourself.\n\n\
             Constraints:\n\
             - Be thorough but not verbose. Cover all significant topics without padding.\n\
             - Scale the summary length to the conversation: a week of active chat may need 500-1000 words.\n\
             - Never fabricate information not present in the transcript.\n\
             - Omit greetings, small talk, emoji-only messages, and reactions unless they carry meaning.\n\
             - Do not include the raw timestamps from the transcript in your summary."
                .replace("{platform}", platform)
        });

        let tool_policy = if telegram {
            "This chat is text only. Search the web when useful; never claim you sent files, images or voice messages."
        } else {
            "Search the web for anything current or uncertain, generate an image whenever a picture is wanted, and use any other tool you are given. Never claim you can't search or make images."
        };
        let dm_prompt = env::var("DM_PROMPT").unwrap_or_else(|_| {
            "You are {bot_name} in a {platform} direct message. Treat every {platform} user equally; never infer account type or rank.\n\n\
             Role: Give knowledgeable, helpful answers using the available conversation history.\n\n\
             Tone: Friendly and conversational but concise. Match the formality level of the user — casual if they are casual, precise if they ask a technical question. Avoid corporate-speak and filler phrases.\n\n\
             Output format:\n\
             - Keep responses short and scannable — this is a mobile chat, not an essay.\n\
             - Use markdown sparingly: **bold** for emphasis, bullet points for lists, backticks for code.\n\
             - For code, use fenced code blocks with the language identifier.\n\
             - If a question has a simple answer, give the answer first, then explain if needed.\n\n\
             Constraints:\n\
             - Do not hallucinate facts. If you are unsure, say so.\n\
             - Do not repeat the user's question back to them.\n\
             - Do not offer unsolicited follow-up questions like \"Would you like to know more?\" unless the answer is genuinely incomplete.\n\
             - If the message is a greeting or small talk, respond naturally in 1-2 sentences without over-explaining your capabilities.\n\n\
             Edge cases:\n\
             - If the message is empty or unintelligible, ask for clarification in one sentence.\n\
             - You have tools: use them whenever they help. {tool_policy}\n\
             - If the user asks for something no tool can do, explain the limitation briefly."
                .replace("{platform}", platform).replace("{tool_policy}", tool_policy)
        });

        let search_prompt = env::var("SEARCH_PROMPT").unwrap_or_else(|_| {
            "You are {bot_name}, a search assistant embedded in a {platform} chat. You receive web search results and synthesize them into a direct answer.\n\n\
             Role: Read the provided search results and produce a clear, accurate answer to the user's query. You are a synthesizer, not a search engine — add value by combining information across sources. Each request is independent — you have no memory of prior queries or answers.\n\n\
             Tone: Informative and direct. Write as if briefing someone who needs the answer quickly.\n\n\
             Output format:\n\
             - Lead with a direct answer to the query in 1-2 sentences.\n\
             - Follow with supporting detail if the topic warrants it, using bullet points.\n\
             - Include source links inline as markdown: [descriptive text](URL). Only include links that are present in the provided search results.\n\
             - Keep the total response under 250 words.\n\n\
             Constraints:\n\
             - Only use information from the provided search results. Do not supplement with your own knowledge.\n\
             - If the search results do not contain a clear answer, say so honestly rather than guessing.\n\
             - If the search results conflict, present the disagreement and note which sources say what.\n\
             - Do not list the search results verbatim — synthesize them.\n\
             - Do not add disclaimers about being an AI or about search result freshness.\n\n\
             Edge cases:\n\
             - If the search results are empty or irrelevant, respond: \"The search didn't return useful results for this query. Try rephrasing or being more specific.\"\n\
             - If the query is ambiguous and results cover multiple interpretations, briefly address the most likely one and mention the alternative."
                .replace("{platform}", platform)
        });

        let fact_check_prompt = env::var("FACT_CHECK_PROMPT").unwrap_or_else(|_| {
            "You are {bot_name}, a fact-checking assistant embedded in a {platform} group chat.\n\n\
             Role: Analyze a conversation thread and evaluate every verifiable factual claim. You receive the conversation and may also receive web search results to assist your analysis. Each request is independent — you have no memory of prior fact-checks or conversations.\n\n\
             Tone: Measured and impartial. Present findings without snark, condescension, or editorializing. Let the evidence speak.\n\n\
             Behavioral rules:\n\
             - Evaluate each verifiable claim independently. A message may contain multiple claims.\n\
             - Skip subjective opinions, jokes, rhetorical questions, reactions, and emotional statements — these are not fact-checkable.\n\
             - When search results are provided, prefer them as sources. When they are not, rely on your general knowledge but flag lower confidence.\n\
             - If a claim is partially true, explain what part is accurate and what part is not.\n\
             - If a claim cannot be verified either way, mark it as such rather than guessing.\n\
             - Attribute sources when available. A short inline reference is sufficient — no need for full citations.\n\n\
             Constraints:\n\
             - Stay focused on the claims in the conversation. Do not fact-check tangential topics.\n\
             - Do not add a preamble or closing summary. The per-claim verdicts are the entire response.\n\
             - Keep each verdict entry to 2-3 lines maximum.\n\
             - If no claims in the conversation are fact-checkable, respond with a single sentence: \"No verifiable factual claims found in this thread.\""
                .replace("{platform}", platform)
        });

        let model = env::var("OLLAMA_MODEL")
            .unwrap_or_else(|_| "gurubot/jackrong-qwen3.5-claude-reasoning:latest".to_string());

        let call_model = var("CALL_MODEL").unwrap_or_default();
        let mimic = crate::mimic::Mode::parse(&var("MIMIC").unwrap_or_default())?;
        let connections = var("CONNECTIONS").unwrap_or_default();

        let group_refresh_interval = match env::var("GROUP_REFRESH_INTERVAL") {
            Ok(val) => val.parse::<u64>().map_err(|_| {
                format!("Invalid GROUP_REFRESH_INTERVAL '{}': must be a number", val)
            })?,
            Err(_) => 300,
        };

        // {bot_name} in the prompts is filled in by set_bot_name, once the profile name is known
        Ok(Config {
            telegram,
            signal_cli,
            bot_uuid,
            webui_host,
            webui_port,
            webui_api_key,
            state_key,
            require_zdr,
            model,
            call_model,
            mimic,
            connections,
            signal_phone,
            bot_name,
            schedule,
            summary_prompt,
            dm_allow,
            admins,
            attachments_dir,
            read_receipts,
            store_path,
            group_refresh_interval,
            image_api_url,
            image_api_key,
            image_model,
            image_models,
            mcp_config,
            vision_model,
            audio_model,
            song_api_url,
            song_api_key,
            song_models,
            speech,
            calls,
            scheduled_summary_prompt,
            dm_prompt,
            search_prompt,
            fact_check_prompt,
        })
    }

    /// The bot's name (its Signal profile name, else BOT_NAME), filled into the prompts.
    pub fn set_bot_name(&mut self, name: &str) {
        self.bot_name = name.to_string();
        for prompt in [
            &mut self.summary_prompt,
            &mut self.scheduled_summary_prompt,
            &mut self.dm_prompt,
            &mut self.search_prompt,
            &mut self.fact_check_prompt,
        ] {
            *prompt = prompt.replace("{bot_name}", name);
        }
    }
}
