//! Opt-in development telemetry. No chat text, external identifiers, errors,
//! credentials, URLs, tool arguments or arbitrary provider values on disk.
use serde_json::{json, Value};
use std::{
    cell::Cell,
    collections::hash_map::RandomState,
    fs::{File, OpenOptions},
    hash::BuildHasher,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::Instant,
};

const LIMIT: usize = 8 * 1024 * 1024;
struct Sink {
    file: File,
    remaining: usize,
}
struct Trace {
    sink: Mutex<Sink>,
    start: Instant,
    keys: RandomState,
    probes: Vec<String>,
}
static TRACE: OnceLock<Trace> = OnceLock::new();
thread_local! {
    static CURRENT: Cell<Option<u64>> = const { Cell::new(None) };
    static REQUEST: Cell<Option<u64>> = const { Cell::new(None) };
}

// Keep JSON construction and text scans off the normal path.
macro_rules! event {
    ($stage:literal, $($fields:tt)*) => {
        if crate::trace::enabled() {
            crate::trace::record($stage, serde_json::json!({$($fields)*}));
        }
    };
}
pub(crate) use event;

/// Separate concurrent requests and distinguish reviews/retries of the same turn.
pub fn attempt<T, E>(
    model: &str,
    index: usize,
    run: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    if !enabled() {
        return run();
    }
    let previous = REQUEST.replace(Some(NEXT.fetch_add(1, Ordering::Relaxed)));
    let start = Instant::now();
    event!("inference.start", "attempt":index+1, "model_key":id(model,0));
    let result = run();
    event!("inference.end", "ok":result.is_ok(), "duration_ms":start.elapsed().as_millis());
    REQUEST.set(previous);
    result
}

impl Sink {
    fn open(path: &std::path::Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        Ok(Self {
            file,
            remaining: LIMIT,
        })
    }
    fn line(&mut self, data: &[u8]) -> io::Result<()> {
        if data.len() > self.remaining {
            return Err(io::Error::other("trace full"));
        }
        self.file.write_all(data)?;
        self.remaining -= data.len();
        Ok(())
    }
}

pub fn init(telegram: bool) -> io::Result<()> {
    let Some(path) = std::env::var_os("CRAWLY_TRACE_PATH") else {
        return Ok(());
    };
    let probes: Vec<_> = std::env::var("CRAWLY_TRACE_PROBES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if probes.len() > 16 || probes.iter().any(|s| s.len() > 64) {
        return Err(io::Error::other(
            "use at most 16 probes, each at most 64 bytes",
        ));
    }
    let trace = Trace {
        sink: Mutex::new(Sink::open(path.as_ref())?),
        start: Instant::now(),
        keys: RandomState::new(),
        probes,
    };
    TRACE
        .set(trace)
        .map_err(|_| io::Error::other("trace already initialized"))?;
    event!("start", "version":1, "telegram":telegram);
    Ok(())
}

pub fn enabled() -> bool {
    TRACE.get().is_some()
}

// Opaque per-run joins, not persistent hashes of text or participant names.
pub fn id(chat: &str, timestamp: i64) -> String {
    format!("{:016x}", key(chat, timestamp))
}
fn key(chat: &str, timestamp: i64) -> u64 {
    TRACE
        .get()
        .map_or(0, |t| t.keys.hash_one((chat, timestamp)))
}

pub struct Scope(Option<u64>);
impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.set(self.0);
    }
}
pub fn scope(chat: &str, timestamp: i64) -> Scope {
    Scope(CURRENT.replace(Some(key(chat, timestamp))))
}

pub(crate) fn record(stage: &'static str, data: Value) {
    let Some(t) = TRACE.get() else { return };
    let Ok(mut sink) = t.sink.lock() else { return };
    if sink.remaining == 0 {
        return;
    }
    let row = json!({"ms":t.start.elapsed().as_millis(), "turn": CURRENT.get().map(|n|format!("{n:016x}")), "request":REQUEST.get(), "event":stage, "data":data});
    if sink.line(format!("{row}\n").as_bytes()).is_err() {
        sink.remaining = 0;
        eprintln!("Development trace stopped (size limit or write failure)");
    }
}

// For synthetic tests: locate specific markers by slot, never record their text.
pub fn hits(text: &str) -> Vec<usize> {
    let Some(t) = TRACE.get().filter(|t| !t.probes.is_empty()) else {
        return vec![];
    };
    let lower = text.to_ascii_lowercase();
    t.probes
        .iter()
        .enumerate()
        .filter_map(|(i, p)| lower.contains(p).then_some(i))
        .collect()
}

pub fn request(body: &Value) {
    if !enabled() {
        return;
    }
    let rows = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let role = match m["role"].as_str() {
                Some("assistant") => "assistant",
                Some("user") => "user",
                Some("system") => "system",
                Some("tool") => "tool",
                _ => "other",
            };
            let text = m["content"].as_str();
            json!({"role":role,"bytes":text.map(str::len),"hits":text.map(hits)})
        })
        .collect::<Vec<_>>();
    event!("inference.request", "rows":rows,"tools":body["tools"].as_array().map_or(0,Vec::len),"stream":body["stream"].as_bool());
}

pub fn response(message: &Value, usage: &Value) {
    event!("inference.response", "bytes":message["content"].as_str().map(str::len),
        "hits":message["content"].as_str().map(hits), "calls":message["tool_calls"].as_array().map_or(0,Vec::len),
        "input":usage["prompt_tokens"].as_u64(), "cached":usage["prompt_tokens_details"]["cached_tokens"].as_u64(), "output":usage["completion_tokens"].as_u64());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn private_bounded_no_overwrite() {
        let path = std::env::temp_dir().join(format!("crawly-trace-{}", std::process::id()));
        let mut sink = Sink::open(&path).unwrap();
        assert_eq!(
            sink.file.metadata().unwrap().permissions().mode() & 0o077,
            0
        );
        sink.remaining = 4;
        sink.line(b"one\n").unwrap();
        assert!(sink.line(b"two\n").is_err());
        assert!(Sink::open(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"one\n");
        std::fs::remove_file(path).unwrap();
    }
}
