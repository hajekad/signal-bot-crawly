//! Speech: recognition and synthesis on OpenRouter, always with zero data retention. Used
//! for voice-message replies and calls. Audio is converted over pipes, never written to disk.

use crate::{audio, mcp, webui};
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Clone)]
pub struct Settings {
    /// OpenRouter's API base, e.g. https://openrouter.ai/api/v1
    pub api_url: String,
    /// Empty: no speech
    pub api_key: String,
    pub stt_model: String,
    pub tts_model: String,
    pub tts_voice: String,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

pub fn init(settings: Settings) {
    let _ = SETTINGS.set(settings);
}

fn settings() -> Option<&'static Settings> {
    SETTINGS.get().filter(|s| !s.api_key.is_empty())
}

pub fn enabled() -> bool {
    settings().is_some()
}

/// Only providers that keep nothing and train on nothing; requests fail rather than fall back.
fn private() -> Value {
    json!({"zdr": true, "data_collection": "deny"})
}

fn error_text(status: u16, body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let msg = v["error"]["message"].as_str().unwrap_or("error");
    format!("HTTP {}: {}", status, msg)
}

/// What was said in a WAV clip.
pub fn transcribe(wav: &[u8]) -> Result<String, String> {
    use base64::prelude::*;
    let s = settings().ok_or("speech is off")?;
    let body = json!({
        "model": s.stt_model,
        "input_audio": {"data": BASE64_STANDARD.encode(wav), "format": "wav"},
        "provider": private(),
    });
    let mut resp = mcp::http_agent(Duration::from_secs(60))
        .post(&format!("{}/audio/transcriptions", s.api_url))
        .header("Authorization", &format!("Bearer {}", s.api_key))
        .send_json(&body)
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    if status != 200 {
        return Err(error_text(status, &bytes));
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(v["text"].as_str().unwrap_or("").trim().to_string())
}

/// The speech request for `text`; its body is the audio, streamed as it's made.
fn speech_request(text: &str) -> Result<ureq::http::Response<ureq::Body>, String> {
    let s = settings().ok_or("speech is off")?;
    let body = json!({
        "model": s.tts_model,
        "voice": s.tts_voice,
        "input": webui::redact_phone_numbers(text),
        "response_format": "mp3",
        "provider": private(),
    });
    let mut resp = mcp::http_agent(Duration::from_secs(120))
        .post(&format!("{}/audio/speech", s.api_url))
        .header("Authorization", &format!("Bearer {}", s.api_key))
        .send_json(&body)
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if status != 200 {
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_vec()
            .unwrap_or_default();
        return Err(error_text(status, &bytes));
    }
    Ok(resp)
}

/// `text` spoken, as a Signal voice message (AAC).
pub fn voice_note(text: &str) -> Result<Vec<u8>, String> {
    let mut resp = speech_request(text)?;
    let mp3 = resp
        .body_mut()
        .with_config()
        .limit(32 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    audio::to_voice_note(&mp3).ok_or_else(|| "converting the speech failed".to_string())
}

/// `text` spoken into a call: `on_pcm` gets call audio as soon as it's synthesized, and
/// returns false to cut it off (they started talking).
pub fn speak(text: &str, on_pcm: impl FnMut(&[u8]) -> bool) -> Result<(), String> {
    let resp = speech_request(text)?;
    let reader = resp.into_body().into_reader();
    if audio::stream_to_call_pcm(Box::new(reader), on_pcm) {
        Ok(())
    } else {
        Err("no speech came back".to_string())
    }
}

/// What to say aloud for a written answer, and the links in it (which aren't read out).
/// `actions`: roleplay text, where *asterisks* mark actions rather than emphasis.
pub fn speakable(text: &str, actions: bool) -> (String, Vec<String>) {
    static LINK: OnceLock<regex::Regex> = OnceLock::new();
    static MARKUP: OnceLock<regex::Regex> = OnceLock::new();
    static ACTION: OnceLock<regex::Regex> = OnceLock::new();
    static TAG: OnceLock<regex::Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| regex::Regex::new(r#"https?://[^\s<>"'`\]\[)(]+"#).unwrap());
    let links: Vec<String> = link
        .find_iter(text)
        .map(|m| {
            m.as_str()
                .trim_end_matches(['.', ',', ';', ':', '!', '?'])
                .to_string()
        })
        .collect();
    // [label](url) keeps its label
    let mut out = regex::Regex::new(r"\[([^\]]*)\]\([^)]*\)")
        .unwrap()
        .replace_all(text, "$1")
        .into_owned();
    out = link.replace_all(&out, "").into_owned();
    // Bracketed markers, e.g. [react 😂]
    out = TAG
        .get_or_init(|| regex::Regex::new(r"\[[^\]]{0,40}\]").unwrap())
        .replace_all(&out, "")
        .into_owned();
    if actions {
        out = ACTION
            .get_or_init(|| regex::Regex::new(r"(?s)(^|[^*])\*[^*\n]+\*").unwrap())
            .replace_all(&out, "$1")
            .into_owned();
    }
    out = MARKUP
        .get_or_init(|| regex::Regex::new(r"[*_`~#>|]+").unwrap())
        .replace_all(&out, "")
        .into_owned();
    let spoken = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (spoken, links)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_speakable_drops_markup_links_and_markers() {
        let (s, links) = speakable(
            "**Found it** [react 👍]: see [the page](https://a.cz/x) or https://b.de/y.",
            false,
        );
        assert_eq!(s, "Found it : see the page or");
        assert_eq!(links, vec!["https://a.cz/x", "https://b.de/y"]);
    }

    /// Real requests: OPENROUTER_API_KEY=... cargo test --bin signal-bot-crawly -- --ignored speech
    #[test]
    #[ignore]
    fn test_speech_round_trip() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        init(Settings {
            api_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: std::env::var("OPENROUTER_API_KEY").unwrap(),
            stt_model: "mistralai/voxtral-mini-transcribe-3-0".to_string(),
            tts_model: "elevenlabs/eleven-flash-v2.5".to_string(),
            tts_voice: "adam".to_string(),
        });
        let aac = voice_note("Dobrý den, tady je hlasová zpráva.").unwrap();
        assert_eq!(audio::kind(&aac).map(|k| k.1), Some("aac"));
        let started = std::time::Instant::now();
        let mut first = None;
        let mut pcm = Vec::new();
        speak("Hello, this is a call.", |c| {
            first.get_or_insert(started.elapsed());
            pcm.extend_from_slice(c);
            true
        })
        .unwrap();
        eprintln!(
            "first audio after {:?}, {} bytes",
            first.unwrap(),
            pcm.len()
        );
        let heard = transcribe(&audio::call_pcm_to_wav16k(&pcm)).unwrap();
        assert!(heard.to_lowercase().contains("call"), "{}", heard);
    }

    #[test]
    fn test_speakable_skips_roleplay_actions() {
        let (s, _) = speakable("*leans back* Well, hello there. *grins*", true);
        assert_eq!(s, "Well, hello there.");
        let (s, _) = speakable("*leans back* Well", false);
        assert_eq!(s, "leans back Well");
    }
}
