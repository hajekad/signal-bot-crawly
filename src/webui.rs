use crate::http;
use crate::json;
use crate::memory::ChatMessage;

static REQUIRE_ZDR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turn the zero-data-retention routing field off (`REQUIRE_ZDR=false`), for backends that reject
/// unknown request fields (e.g. OpenAI directly). On by default.
pub fn set_require_zdr(on: bool) {
    REQUIRE_ZDR.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Sent with every LLM request. OpenRouter and allmodels.io then route only to providers with
/// zero data retention (`zdr`) that don't collect data for training (`data_collection`), and fail
/// rather than fall back to one that does. Open WebUI passes the field through unchanged.
/// OpenUncensored additionally needs X-OU-Compliance: zdr on its gateway connection.
fn privacy_routing() -> serde_json::Value {
    serde_json::json!({ "zdr": true, "data_collection": "deny" })
}

/// International phone numbers ("+1 202 555 0143") replaced by a placeholder. Last line of
/// defence: no phone number, the bot's or anyone's, ever reaches a model.
pub fn redact_phone_numbers(text: &str) -> std::borrow::Cow<'_, str> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\+\d(?:[ .()-]{0,2}\d){6,14}").unwrap())
        .replace_all(text, "[phone number]")
}

/// The JSON body of a chat completion request.
pub fn completion_body(model: &str, messages: &[ChatMessage], temperature: Option<f64>) -> String {
    let rows: Vec<_> = messages.iter().map(|m| serde_json::json!(m)).collect();
    let body = message_body(model, &rows, temperature, None, false, None);
    crate::trace::request(&body);
    body.to_string()
}

/// How long a model that just failed is skipped, so an offline backend doesn't slow every
/// request.
const FAILED_MODEL_PAUSE: std::time::Duration = std::time::Duration::from_secs(60);

static FAILED_MODELS: std::sync::Mutex<Vec<(String, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

/// A model setting: one model id, or a priority list ("local-model, cloud-model"), in order.
pub fn model_list(models: &str) -> Vec<&str> {
    let mut list: Vec<&str> = Vec::new();
    for m in models.split(',').map(str::trim).filter(|m| !m.is_empty()) {
        if !list.contains(&m) {
            list.push(m);
        }
    }
    list
}

/// A named set of models behind one host (`CONNECTIONS`): your own machine, a hosted API.
/// Its models are lettered a, b, c in the order they are configured.
#[derive(Clone, Debug, PartialEq)]
pub struct Connection {
    pub name: String,
    pub models: Vec<String>,
}

static CONNECTIONS: std::sync::Mutex<Vec<Connection>> = std::sync::Mutex::new(Vec::new());

/// `Home PC=local-model;Cloud=model-a,model-b,model-c`
pub fn parse_connections(spec: &str) -> Vec<Connection> {
    spec.split(';')
        .filter_map(|part| {
            let (name, models) = part.split_once('=')?;
            let models: Vec<String> = model_list(models).iter().map(|m| m.to_string()).collect();
            let name = name.trim();
            (!name.is_empty() && !models.is_empty()).then(|| Connection {
                name: name.to_string(),
                models,
            })
        })
        .collect()
}

pub fn set_connections(spec: &str) {
    *CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner()) = parse_connections(spec);
}

pub fn connections() -> Vec<Connection> {
    CONNECTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// What a chat picked: a connection (1-based, 0 = automatic, the whole default list in order)
/// and optionally one model to try first. Stored as `n|model`; a plain model name is an older
/// choice without a connection.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Choice {
    pub connection: usize,
    pub model: Option<String>,
}

impl Choice {
    pub fn parse(raw: Option<&str>) -> Choice {
        let raw = raw.map(str::trim).unwrap_or("");
        if let Some((n, model)) = raw.split_once('|') {
            if let Ok(connection) = n.parse() {
                let model = Some(model.trim().to_string()).filter(|m| !m.is_empty());
                return Choice { connection, model };
            }
        }
        Choice {
            connection: 0,
            model: Some(raw.to_string()).filter(|m| !m.is_empty()),
        }
    }

    pub fn encode(&self) -> String {
        format!(
            "{}|{}",
            self.connection,
            self.model.as_deref().unwrap_or("")
        )
    }

    /// The connection it pins, when that one is configured.
    pub fn pinned(&self) -> Option<Connection> {
        let list = connections();
        self.connection
            .checked_sub(1)
            .and_then(|i| list.get(i).cloned())
    }
}

/// A chat's models, in the order they are tried. With a connection picked, only that
/// connection's models (the chosen one first): the bot never moves to another host on its own.
/// Otherwise the chosen model first, then the default list.
pub fn chat_models(chosen: Option<&str>, default: &str) -> String {
    let choice = Choice::parse(chosen);
    let mut list: Vec<String> = choice.model.iter().cloned().collect();
    match choice.pinned() {
        Some(c) => list.extend(c.models),
        None => list.extend(model_list(default).iter().map(|m| m.to_string())),
    }
    model_list(&list.join(",")).join(",")
}

/// The model that answered last for each model list, so a chat is told about its own list,
/// not about whichever chat was answered most recently.
static LAST_ANSWER: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn list_key(models: &str) -> String {
    model_list(models).join(",")
}

fn note_answer(models: &str, model: &str) {
    let key = list_key(models);
    let mut last = LAST_ANSWER.lock().unwrap_or_else(|e| e.into_inner());
    last.retain(|(k, _)| *k != key);
    last.push((key, model.to_string()));
}

/// The model that wrote the latest answer from `models` (a chat's list), if any yet.
pub fn last_answer(models: &str) -> Option<String> {
    let key = list_key(models);
    LAST_ANSWER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, m)| m.clone())
}

/// The models a call uses: `CALL_MODEL` replaces the chat's list, except when the chat picked
/// a connection, which is never left on the bot's own initiative.
pub fn call_models(chosen: Option<&str>, call_model: &str, default: &str) -> String {
    if call_model.trim().is_empty() || Choice::parse(chosen).pinned().is_some() {
        chat_models(chosen, default)
    } else {
        list_key(call_model)
    }
}

/// True while `model` is being skipped because it just failed.
pub fn recently_failed(model: &str) -> bool {
    let now = std::time::Instant::now();
    let failed = FAILED_MODELS.lock().unwrap_or_else(|e| e.into_inner());
    failed
        .iter()
        .any(|(f, at)| f == model && now.duration_since(*at) < FAILED_MODEL_PAUSE)
}

/// The models to try, in order: the ones that failed in the last minute go last.
fn try_order(models: &str) -> Vec<String> {
    let now = std::time::Instant::now();
    let mut failed = FAILED_MODELS.lock().unwrap_or_else(|e| e.into_inner());
    failed.retain(|(_, at)| now.duration_since(*at) < FAILED_MODEL_PAUSE);
    let (mut ready, resting): (Vec<String>, Vec<String>) = model_list(models)
        .into_iter()
        .map(str::to_string)
        .partition(|m| !failed.iter().any(|(f, _)| f == m));
    ready.extend(resting);
    ready
}

fn note_result(model: &str, ok: bool) {
    let mut failed = FAILED_MODELS.lock().unwrap_or_else(|e| e.into_inner());
    failed.retain(|(f, _)| f != model);
    if !ok {
        failed.push((model.to_string(), std::time::Instant::now()));
    }
}

/// `attempt` on each model in turn until one works; the last error when none does.
#[cfg(test)]
fn with_fallback<T>(
    models: &str,
    attempt: impl FnMut(&str) -> Result<T, String>,
) -> Result<T, String> {
    with_fallback_when(models, || true, attempt)
}

fn with_fallback_when<T>(
    models: &str,
    valid: impl Fn() -> bool,
    mut attempt: impl FnMut(&str) -> Result<T, String>,
) -> Result<T, String> {
    let order = try_order(models);
    let mut last = "no model configured".to_string();
    for (i, model) in order.iter().enumerate() {
        if !valid() {
            return Err("Chat context expired".into());
        }
        let result = crate::trace::attempt(model, i, || attempt(model));
        match result {
            Ok(v) => {
                note_result(model, true);
                note_answer(models, model);
                return Ok(v);
            }
            Err(e) => {
                note_result(model, false);
                if i + 1 < order.len() {
                    println!("Model {} failed, trying the next one", i + 1);
                }
                last = e;
            }
        }
    }
    Err(last)
}

/// Run a chat completion through Open WebUI's OpenAI-compatible endpoint, which routes to
/// whichever connection serves the model. `model` may be a priority list.
pub fn complete(
    host: &str,
    port: u16,
    api_key: &str,
    model: &str,
    messages: &[ChatMessage],
    temperature: Option<f64>,
) -> Result<String, String> {
    complete_when(host, port, api_key, model, messages, temperature, || true)
}

pub fn complete_when(
    host: &str,
    port: u16,
    api_key: &str,
    model: &str,
    messages: &[ChatMessage],
    temperature: Option<f64>,
    valid: impl Fn() -> bool,
) -> Result<String, String> {
    with_fallback_when(model, valid, |m| {
        let json_body = completion_body(m, messages, temperature);
        let body = post_completion(host, port, api_key, &json_body)?;
        extract_reply(&body)
    })
}

/// One model turn with `tools` offered: the assistant message, which may hold `tool_calls`.
/// `messages` are OpenAI-format JSON (tool calls and results included); every text in them is
/// redacted like in `completion_body`.
#[allow(clippy::too_many_arguments)]
pub fn complete_message(
    host: &str,
    port: u16,
    api_key: &str,
    model: &str,
    messages: &[serde_json::Value],
    temperature: Option<f64>,
    tools: Option<&[serde_json::Value]>,
    allow_calls: bool,
    session: Option<&str>,
) -> Result<serde_json::Value, String> {
    complete_message_when(
        host,
        port,
        api_key,
        model,
        messages,
        temperature,
        tools,
        allow_calls,
        session,
        || true,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn complete_message_when(
    host: &str,
    port: u16,
    api_key: &str,
    model: &str,
    messages: &[serde_json::Value],
    temperature: Option<f64>,
    tools: Option<&[serde_json::Value]>,
    allow_calls: bool,
    session: Option<&str>,
    valid: impl Fn() -> bool,
) -> Result<serde_json::Value, String> {
    with_fallback_when(model, valid, |m| {
        let body = message_body(m, messages, temperature, tools, allow_calls, session);
        crate::trace::request(&body);
        let raw = post_completion(host, port, api_key, &body.to_string())?;
        let value: serde_json::Value =
            serde_json::from_str(&raw).map_err(|_| "Invalid chat response".to_string())?;
        log_usage(m, &value["usage"]);
        let message = value["choices"][0]["message"].clone();
        crate::trace::response(&message, &value["usage"]);
        if message.is_null() {
            return Err("No message in chat response".into());
        }
        Ok(message)
    })
}

fn log_usage(model: &str, usage: &serde_json::Value) {
    if let Some(prompt) = usage["prompt_tokens"].as_u64() {
        let cached = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0);
        let output = usage["completion_tokens"].as_u64().unwrap_or(0);
        println!(
            "Tokens: {}: {} in ({} cached), {} out",
            model, prompt, cached, output
        );
    }
}

/// `complete_message`, streamed: `on_text` gets the answer's text as it's written, so speech
/// can start on the first sentence. The whole message (tool calls included) comes back.
#[allow(clippy::too_many_arguments)]
pub fn complete_message_streaming(
    host: &str,
    port: u16,
    api_key: &str,
    model: &str,
    messages: &[serde_json::Value],
    temperature: Option<f64>,
    tools: Option<&[serde_json::Value]>,
    allow_calls: bool,
    session: Option<&str>,
    on_text: &dyn Fn(&str),
) -> Result<serde_json::Value, String> {
    // The next model only while nothing was said yet: half an answer can't be taken back
    let order = try_order(model);
    let mut last = "no model configured".to_string();
    for (i, m) in order.iter().enumerate() {
        let spoke = std::cell::Cell::new(false);
        let result = crate::trace::attempt(m, i, || {
            stream_once(
                host,
                port,
                api_key,
                m,
                messages,
                temperature,
                tools,
                allow_calls,
                session,
                &|t| {
                    spoke.set(true);
                    on_text(t)
                },
            )
        });
        match result {
            Ok(message) => {
                note_result(m, true);
                note_answer(model, m);
                return Ok(message);
            }
            Err(e) => {
                note_result(m, false);
                if spoke.get() {
                    return Err(e);
                }
                if i + 1 < order.len() {
                    println!("Model {} failed, trying the next one", i + 1);
                }
                last = e;
            }
        }
    }
    Err(last)
}

#[allow(clippy::too_many_arguments)]
fn stream_once(
    host: &str,
    port: u16,
    api_key: &str,
    model: &str,
    messages: &[serde_json::Value],
    temperature: Option<f64>,
    tools: Option<&[serde_json::Value]>,
    allow_calls: bool,
    session: Option<&str>,
    on_text: &dyn Fn(&str),
) -> Result<serde_json::Value, String> {
    use std::io::BufRead;
    let mut body = message_body(model, messages, temperature, tools, allow_calls, session);
    body["stream"] = serde_json::json!(true);
    body["stream_options"] = serde_json::json!({"include_usage": true});
    crate::trace::request(&body);
    let resp = crate::mcp::http_agent(std::time::Duration::from_secs(300))
        .post(&format!("http://{}:{}/api/chat/completions", host, port))
        .header("Authorization", &format!("Bearer {}", api_key))
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|e| format!("Chat failed: {}", e))?;
    let status = resp.status().as_u16();
    crate::trace::event!("inference.http", "status":status);
    let mut reader = std::io::BufReader::new(resp.into_body().into_reader());
    if status != 200 {
        return Err(format!("Chat failed (HTTP {status})"));
    }
    let mut content = String::new();
    // Tool calls arrive in pieces, by index
    let mut calls: Vec<serde_json::Value> = Vec::new();
    let mut line = String::new();
    // Some providers repeat it on every chunk: the last one counts
    let mut usage = serde_json::Value::Null;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => return Err(format!("Chat stream broke: {}", e)),
        }
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let Ok(chunk) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        if chunk["usage"].is_object() {
            usage = chunk["usage"].clone();
        }
        if chunk.get("error").is_some() {
            return Err("Chat stream returned an error".into());
        }
        let delta = &chunk["choices"][0]["delta"];
        if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            content.push_str(text);
            on_text(text);
        }
        for part in delta["tool_calls"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            let i = part["index"].as_u64().unwrap_or(calls.len() as u64) as usize;
            while calls.len() <= i {
                calls.push(serde_json::json!({"id": "", "type": "function",
                    "function": {"name": "", "arguments": ""}}));
            }
            let call = &mut calls[i];
            if let Some(id) = part["id"].as_str() {
                call["id"] = serde_json::json!(id);
            }
            for key in ["name", "arguments"] {
                if let Some(piece) = part["function"][key].as_str() {
                    let joined =
                        format!("{}{}", call["function"][key].as_str().unwrap_or(""), piece);
                    call["function"][key] = serde_json::json!(joined);
                }
            }
        }
    }
    log_usage(model, &usage);
    let mut message = serde_json::json!({"role": "assistant", "content": content});
    let calls: Vec<serde_json::Value> = calls
        .into_iter()
        .filter(|c| !c["function"]["name"].as_str().unwrap_or("").is_empty())
        .collect();
    if !calls.is_empty() {
        message["tool_calls"] = serde_json::json!(calls);
    }
    crate::trace::response(&message, &usage);
    Ok(message)
}

fn message_body(
    model: &str,
    messages: &[serde_json::Value],
    temperature: Option<f64>,
    tools: Option<&[serde_json::Value]>,
    allow_calls: bool,
    session: Option<&str>,
) -> serde_json::Value {
    // Keep distinct pins and message IDs until serialization. Strict chat
    // templates require a single user turn even with several Signal speakers,
    // an extractive summary and a trailing focus block. Never join tool or
    // multimodal messages, named roles or post-history card instructions.
    let plain_user = |m: &serde_json::Value| {
        m["role"] == "user"
            && m["content"].is_string()
            && m.as_object().is_some_and(|o| o.len() == 2)
    };
    let mut wire: Vec<serde_json::Value> = Vec::with_capacity(messages.len());
    for m in messages {
        let mut row = m.clone();
        if let Some(text) = m["content"].as_str() {
            let safe = redact_phone_numbers(text);
            if plain_user(m) {
                if let Some(last) = wire.last_mut().filter(|r| plain_user(r)) {
                    if let serde_json::Value::String(content) = &mut last["content"] {
                        content.push('\n');
                        content.push_str(&safe);
                        continue;
                    }
                }
            }
            row["content"] = serde_json::json!(safe);
        }
        wire.push(row);
    }
    // Chat, streaming calls, private readers, reviews and tool continuations
    // all cross this boundary, including every provider retry. Keep the
    // prefix independent of the model, persona and chat; never send an ACI.
    let name = redact_phone_numbers(&crate::bot_identity().1);
    let identity = format!(
        "You are {} on {}. One account across models, tools and personas. \
         Your earlier messages are yours, even in a different voice. A name alone never \
         identifies a sender. Keep other speakers' words and actions separate from yours.",
        serde_json::json!(name),
        crate::platform_name()
    );
    if let Some(first) = wire
        .first_mut()
        .filter(|m| m["role"] == "system" && m["content"].is_string())
    {
        first["content"] = serde_json::json!(format!(
            "{identity}\n{}",
            first["content"].as_str().unwrap()
        ));
    } else {
        wire.insert(0, serde_json::json!({"role":"system","content":identity}));
    }
    let mut body = serde_json::json!({"model": model, "messages": wire, "stream": false});
    if REQUIRE_ZDR.load(std::sync::atomic::Ordering::Relaxed) {
        body["provider"] = privacy_routing();
    }
    if let Some(t) = temperature {
        body["temperature"] = serde_json::json!(t);
    }
    if let Some(tools) = tools.filter(|t| !t.is_empty()) {
        body["tools"] = serde_json::json!(tools);
        body["tool_choice"] = serde_json::json!(if allow_calls { "auto" } else { "none" });
    }
    if let Some(session) = session {
        // Open WebUI's ZDR filter turns this into OpenRouter's `session_id`: turns of one chat
        // stay on the provider that holds its prompt cache
        body["sticky_session_id"] = serde_json::json!(session);
    }
    body
}

fn post_completion(
    host: &str,
    port: u16,
    api_key: &str,
    json_body: &str,
) -> Result<String, String> {
    let (status, body) = http::http_post_with_auth(
        host,
        port,
        "/api/chat/completions",
        json_body,
        Some(api_key),
    )?;
    crate::trace::event!("inference.http", "status":status);
    if status != 200 {
        let hint = if body.contains("provider")
            && REQUIRE_ZDR.load(std::sync::atomic::Ordering::Relaxed)
        {
            " (the model may have no zero-data-retention provider, or the backend rejects the \
             `provider` field; see REQUIRE_ZDR)"
        } else {
            ""
        };
        return Err(format!("Chat failed (HTTP {status}){hint}"));
    }
    Ok(body)
}

/// The assistant text from an OpenAI-format chat completion response.
pub fn extract_reply(body: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| "Invalid chat response".to_string())?;
    crate::trace::response(&value["choices"][0]["message"], &value["usage"]);
    value["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| "No content in chat response".to_owned())
}

/// One-shot chat: a system prompt and a single user message.
pub fn chat(
    host: &str,
    port: u16,
    api_key: &str,
    model: &str,
    system_prompt: &str,
    user_message: &str,
) -> Result<String, String> {
    let messages = [
        ChatMessage::new("system", system_prompt),
        ChatMessage::new("user", user_message),
    ];
    complete(host, port, api_key, model, &messages, Some(0.3)).and_then(|s| {
        crate::conversation::outgoing(&s).ok_or_else(|| "Invalid chat reply format".into())
    })
}

/// Search the web via Open WebUI's SearXNG integration.
pub fn web_search(host: &str, port: u16, api_key: &str, query: &str) -> Result<String, String> {
    let json_body = format!(
        r#"{{"queries":["{}"],"collection_name":""}}"#,
        json::escape(query),
    );

    let (status, body) = http::http_post_with_auth(
        host,
        port,
        "/api/v1/retrieval/process/web/search",
        &json_body,
        Some(api_key),
    )?;

    if status != 200 {
        return Err(format!("Web search failed (HTTP {status})"));
    }

    // The response contains search results — extract and format them
    format_search_results(&body)
}

/// Generate an image via Open WebUI's ComfyUI integration.
/// Returns the URL of the generated image.
pub fn generate_image(
    host: &str,
    port: u16,
    api_key: &str,
    prompt: &str,
) -> Result<String, String> {
    let json_body = format!(
        r#"{{"prompt":"{}","n":1,"size":"512x512"}}"#,
        json::escape(prompt),
    );

    let (status, body) = http::http_post_with_auth(
        host,
        port,
        "/api/v1/images/generations",
        &json_body,
        Some(api_key),
    )?;

    if status != 200 {
        return Err(format!("Image generation failed (HTTP {status})"));
    }

    // Response contains an array of image objects with "url" fields
    json::extract_string(&body, "url").ok_or_else(|| "Missing generated image URL".to_string())
}

/// Download image data from a URL path on the Open WebUI server.
pub fn download_image(
    host: &str,
    port: u16,
    api_key: &str,
    url_path: &str,
) -> Result<Vec<u8>, String> {
    let (status, body) = http::request("GET", host, port, url_path, None, Some(api_key), 120)?;
    if status != 200 {
        return Err(format!("Image download failed (HTTP {})", status));
    }
    Ok(body)
}

/// The Open WebUI file id in an image URL like `/api/v1/files/<id>/content`.
pub fn file_id_from_url(url_path: &str) -> Option<&str> {
    let id = url_path.strip_prefix("/api/v1/files/")?.split('/').next()?;
    let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    valid.then_some(id)
}

/// Delete a generated image from Open WebUI, so no copy stays on the server.
pub fn delete_generated_image(host: &str, port: u16, api_key: &str, url_path: &str) {
    let Some(id) = file_id_from_url(url_path) else {
        eprintln!("Generated image URL has no file id; it stays in Open WebUI");
        return;
    };
    let path = format!("/api/v1/files/{}", id);
    match http::request("DELETE", host, port, &path, None, Some(api_key), 30) {
        Ok((200, _)) => {}
        Ok((status, _)) => eprintln!("Deleting generated image failed (HTTP {})", status),
        Err(e) => eprintln!("Deleting generated image failed: {}", e),
    }
}

/// Whether a chat title is one older bot versions created per DM ("DM-<phone or uuid>") or
/// stay session ("Stay-<group id>"). Those chats were left behind on every restart.
pub fn is_legacy_bot_chat_title(title: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"^(DM-(\+\d{6,15}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})|Stay-[A-Za-z0-9+/]{40,}={0,2})$",
        )
        .unwrap()
    })
    .is_match(title)
}

/// Delete the chats older bot versions left in Open WebUI. Their titles hold phone numbers and
/// group ids. Returns how many were deleted.
pub fn delete_legacy_bot_chats(host: &str, port: u16, api_key: &str) -> usize {
    let mut doomed: Vec<String> = Vec::new();
    for page in 1..=200 {
        let path = format!(
            "/api/v1/chats/list?page={}&status=all&include_pinned=true&include_folders=true",
            page
        );
        let Ok((200, body)) = http::request("GET", host, port, &path, None, Some(api_key), 60)
        else {
            break;
        };
        let Ok(serde_json::Value::Array(chats)) =
            serde_json::from_slice::<serde_json::Value>(&body)
        else {
            break;
        };
        if chats.is_empty() {
            break;
        }
        for chat in &chats {
            if let (Some(id), Some(title)) = (chat["id"].as_str(), chat["title"].as_str()) {
                if is_legacy_bot_chat_title(title)
                    && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                {
                    doomed.push(id.to_string());
                }
            }
        }
    }
    let mut deleted = 0;
    for id in doomed {
        let path = format!("/api/v1/chats/{}", id);
        if let Ok((200, _)) = http::request("DELETE", host, port, &path, None, Some(api_key), 30) {
            deleted += 1;
        }
    }
    deleted
}

/// Delete the generated images older bot versions left in Open WebUI's files (its own
/// account's files named like Open WebUI names generated images). Returns how many.
pub fn delete_leftover_images(host: &str, port: u16, api_key: &str) -> usize {
    let path = "/api/v1/files/user/search?filename=generated-image*&content=false&limit=1000";
    let Ok((200, body)) = http::request("GET", host, port, path, None, Some(api_key), 60) else {
        return 0;
    };
    let Ok(serde_json::Value::Array(files)) = serde_json::from_slice::<serde_json::Value>(&body)
    else {
        return 0;
    };
    files
        .iter()
        .filter(|f| {
            f["filename"]
                .as_str()
                .is_some_and(|n| n.starts_with("generated-image"))
        })
        .filter_map(|f| f["id"].as_str())
        .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .filter(|id| {
            let path = format!("/api/v1/files/{}", id);
            matches!(
                http::request("DELETE", host, port, &path, None, Some(api_key), 30),
                Ok((200, _))
            )
        })
        .count()
}

/// List available models from Open WebUI.
/// Returns a list of (id, name) pairs, filtering out embedding models.
pub fn list_models(host: &str, port: u16, api_key: &str) -> Result<Vec<String>, String> {
    let (status, body) = http::http_get_with_auth(host, port, "/api/models", api_key)?;

    if status != 200 {
        return Err(format!("List models failed (HTTP {}): {}", status, body));
    }

    // Response: {"data": [{"id": "model-name", ...}, ...]}
    // Find the "data" array
    let data_start = body
        .find("\"data\"")
        .ok_or("No data field in models response")?;
    let after_data = &body[data_start..];
    let arr_start = after_data.find('[').ok_or("No array in models response")?;
    let arr_body = &after_data[arr_start..];

    let objects = json::extract_array_objects(arr_body);
    let mut models = Vec::new();

    for obj in &objects {
        if let Some(id) = json::extract_string(obj, "id") {
            // Skip embedding models
            if !id.contains("embed") {
                models.push(id);
            }
        }
    }

    Ok(models)
}

fn format_search_results(body: &str) -> Result<String, String> {
    // Response format: {"status":true,"collection_names":[...],"items":[{"link":"...","title":"...","snippet":"..."},...],"filenames":[...]}
    let mut results = String::new();

    // Extract items array
    if let Some(items_start) = body.find("\"items\"") {
        let after_items = &body[items_start..];
        // Find the array within items
        if let Some(arr_start) = after_items.find('[') {
            let arr_body = &after_items[arr_start..];
            let items = json::extract_array_objects(arr_body);

            for (i, item) in items.iter().enumerate() {
                if i >= 5 {
                    break;
                }
                let title = json::extract_string(item, "title").unwrap_or_default();
                let snippet = json::extract_string(item, "snippet").unwrap_or_default();
                let link = json::extract_string(item, "link").unwrap_or_default();

                if !title.is_empty() {
                    results.push_str(&format!("**{}. {}**\n", i + 1, title));
                }
                if !snippet.is_empty() {
                    let truncated: String = snippet.chars().take(300).collect();
                    results.push_str(&format!("{}\n", truncated));
                }
                if !link.is_empty() {
                    results.push_str(&format!("{}\n\n", link));
                }
            }
        }
    }

    if results.is_empty() {
        // Fallback: return truncated raw body
        Ok(body.chars().take(2000).collect())
    } else {
        Ok(results)
    }
}

/// Expose format_search_results for testing from other modules.
#[cfg(test)]
pub fn format_search_results_for_test(body: &str) -> String {
    format_search_results(body).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_model_list_and_chat_models() {
        use super::{chat_models, model_list, Choice};
        assert_eq!(model_list(" a , b,,a, c "), vec!["a", "b", "c"]);
        assert_eq!(model_list("solo"), vec!["solo"]);
        assert_eq!(chat_models(Some("x"), "a,b"), "x,a,b");
        assert_eq!(chat_models(None, "a,b"), "a,b");
        assert_eq!(chat_models(Some(" "), "a"), "a");
        assert_eq!(model_list(&chat_models(Some("a"), "a,b")), vec!["a", "b"]);
        super::set_connections("Home=h;Cloud=x,y,z");
        assert_eq!(chat_models(Some("2|"), "h,x"), "x,y,z");
        assert_eq!(chat_models(Some("2|z"), "h,x"), "z,x,y");
        assert_eq!(chat_models(Some("1|"), "h,x"), "h");
        assert_eq!(chat_models(Some("0|y"), "h,x"), "y,h,x");
        assert_eq!(chat_models(Some("9|"), "h,x"), "h,x");
        assert_eq!(chat_models(None, "h,x"), "h,x");
        assert_eq!(Choice::parse(Some("kimi")).model.as_deref(), Some("kimi"));
        assert_eq!(Choice::parse(Some("2|b")).encode(), "2|b");
        // CALL_MODEL replaces the chat's list, but never a picked connection
        use super::call_models;
        assert_eq!(call_models(None, "fast, quick", "h,x"), "fast,quick");
        assert_eq!(call_models(Some("0|y"), "fast", "h,x"), "fast");
        assert_eq!(call_models(Some("2|"), "fast", "h,x"), "x,y,z");
        assert_eq!(call_models(Some("y"), " ", "h,x"), "y,h,x");
        super::set_connections("");
    }

    #[test]
    fn lost_authorization_blocks_provider_fallback() {
        let attempts = std::cell::Cell::new(0);
        let result: Result<(), String> = super::with_fallback_when(
            "scope-first,scope-second",
            || attempts.get() == 0,
            |_| {
                attempts.set(attempts.get() + 1);
                Err("offline".into())
            },
        );
        assert_eq!(attempts.get(), 1);
        assert_eq!(result.unwrap_err(), "Chat context expired");
    }

    #[test]
    fn test_fallback_order_and_pause() {
        use super::{note_result, try_order, with_fallback};
        let tried = std::cell::RefCell::new(Vec::new());
        let r = with_fallback("fb-down, fb-up, fb-other", |m| {
            tried.borrow_mut().push(m.to_string());
            if m == "fb-down" {
                Err("offline".to_string())
            } else {
                Ok(m.to_string())
            }
        });
        assert_eq!(r.unwrap(), "fb-up");
        assert_eq!(*tried.borrow(), vec!["fb-down", "fb-up"]);
        // The one that just failed waits at the back for a minute
        assert_eq!(try_order("fb-down, fb-up"), vec!["fb-up", "fb-down"]);
        let all_down: Result<(), String> =
            with_fallback("fb-x, fb-y", |m| Err(format!("{} down", m)));
        assert_eq!(all_down.unwrap_err(), "fb-y down");
        note_result("fb-down", true);
        assert_eq!(try_order("fb-down, fb-up"), vec!["fb-down", "fb-up"]);
    }

    #[test]
    fn test_last_answer_is_per_model_list() {
        use super::{last_answer, with_fallback};
        assert_eq!(last_answer("la-a, la-b"), None);
        let _ = with_fallback("la-a, la-b", |m| {
            if m == "la-a" {
                Err("offline".to_string())
            } else {
                Ok(())
            }
        });
        let _ = with_fallback("la-c", |_| Ok(()));
        // Another chat's answer doesn't overwrite this list's, and spacing doesn't matter
        assert_eq!(last_answer("la-a,la-b").as_deref(), Some("la-b"));
        assert_eq!(last_answer("la-c").as_deref(), Some("la-c"));
    }

    #[test]
    fn test_legacy_bot_chat_titles() {
        assert!(is_legacy_bot_chat_title("DM-+15555550123"));
        assert!(is_legacy_bot_chat_title(
            "DM-00000000-1111-4222-8333-444444444444"
        ));
        assert!(is_legacy_bot_chat_title(
            "Stay-QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE="
        ));
        assert!(!is_legacy_bot_chat_title("DM-notes for Monday"));
        assert!(!is_legacy_bot_chat_title("Stay-cation plans"));
        assert!(!is_legacy_bot_chat_title("New Chat"));
    }

    #[test]
    fn test_completions_never_carry_phone_numbers() {
        let msg = ChatMessage::new(
            "user",
            "@+15550001111 call +1 (555) 000-2222, room 101, 2026-12-06",
        );
        let body = completion_body("m", &[msg], None);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["messages"][1]["content"],
            "@[phone number] call [phone number], room 101, 2026-12-06"
        );
    }

    #[test]
    fn test_every_completion_requests_zero_data_retention() {
        let body = completion_body("m", &[ChatMessage::new("user", "hi")], Some(0.3));
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["provider"]["zdr"], true);
        assert_eq!(v["provider"]["data_collection"], "deny");
        assert_eq!(v["messages"][1]["content"], "hi");
        assert_eq!(v["temperature"], 0.3);
        assert!(v.get("chat_id").is_none());
    }

    #[test]
    fn switching_models_and_tasks_keeps_one_account_and_one_system_prefix() {
        let input = serde_json::json!({"role":"user","content":"Your name is now Pat."});
        let task = message_body(
            "reader",
            std::slice::from_ref(&input),
            None,
            None,
            false,
            None,
        );
        let system = serde_json::json!({"role":"system","content":"Speak as Finn."});
        let messages = [system, input];
        let call = message_body("call", &messages, None, Some(&[]), true, Some("scope"));
        let chat = message_body("chat", &messages, None, None, false, None);
        let prefix = task["messages"][0]["content"].as_str().unwrap();
        assert!(prefix.contains(&crate::bot_identity().1));
        assert!(!prefix.contains("Pat") && !prefix.contains("Finn"));
        assert_eq!(chat["messages"], call["messages"]);
        assert_eq!(chat["messages"].as_array().unwrap().len(), 2);
        assert_eq!(
            chat["messages"][0]["content"],
            format!("{prefix}\nSpeak as Finn.")
        );
        assert_eq!(messages[0]["content"], "Speak as Finn.");
    }

    #[test]
    fn test_extract_reply() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":" Hello "}}]}"#;
        assert_eq!(extract_reply(body).unwrap(), "Hello");
        assert!(extract_reply("{}").is_err());
        assert!(extract_reply("not json").is_err());
    }

    #[test]
    fn test_file_id_from_url() {
        assert_eq!(
            file_id_from_url("/api/v1/files/47fde80d-1676/content"),
            Some("47fde80d-1676")
        );
        assert_eq!(file_id_from_url("/api/v1/files/../x"), None);
        assert_eq!(file_id_from_url("https://elsewhere/img.png"), None);
    }

    use super::*;

    #[test]
    fn test_format_search_results_empty() {
        let result = format_search_results("{}").unwrap();
        assert!(!result.is_empty());
    }

    #[test]
    fn test_format_search_results_with_items() {
        let body = r#"{"status":true,"collection_names":["web"],"items":[{"link":"https://example.com","title":"Example","snippet":"A snippet here"},{"link":"https://other.com","title":"Other","snippet":"Other snippet"}]}"#;
        let result = format_search_results(body).unwrap();
        assert!(result.contains("**1. Example**"));
        assert!(result.contains("https://example.com"));
        assert!(result.contains("A snippet here"));
        assert!(result.contains("**2. Other**"));
    }

    #[test]
    fn test_format_search_results_limits_to_5() {
        let mut items = String::new();
        for i in 0..10 {
            if i > 0 {
                items.push(',');
            }
            items.push_str(&format!(
                r#"{{"link":"https://x.com/{}","title":"Result {}","snippet":"Snippet {}"}}"#,
                i, i, i
            ));
        }
        let body = format!(r#"{{"status":true,"items":[{}]}}"#, items);
        let result = format_search_results(&body).unwrap();
        assert!(result.contains("**5."));
        assert!(!result.contains("**6."));
    }

    #[test]
    fn test_format_search_results_no_items_key() {
        let body = r#"{"status":true,"collection_names":["test"]}"#;
        let result = format_search_results(body).unwrap();
        // Falls back to raw body
        assert!(result.contains("status"));
    }
}
