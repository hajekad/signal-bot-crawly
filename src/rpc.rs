//! Newline-delimited JSON-RPC 2.0 against a signal-cli daemon, over a unix
//! socket or TCP. Responses and notifications share one stream, so a call
//! queues any notifications that arrive before its response instead of
//! dropping them.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

/// Where the daemon listens: `signal-cli daemon --socket PATH` or `--tcp HOST:PORT`.
#[derive(Debug, Clone, PartialEq)]
pub enum Endpoint {
    Unix(String),
    Tcp(String),
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Unix(p) => write!(f, "unix:{}", p),
            Endpoint::Tcp(a) => write!(f, "tcp:{}", a),
        }
    }
}

enum Conn {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Conn {
    fn set_read_timeout(&self, d: Duration) -> std::io::Result<()> {
        match self {
            Conn::Unix(s) => s.set_read_timeout(Some(d)),
            Conn::Tcp(s) => s.set_read_timeout(Some(d)),
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Unix(s) => s.read(buf),
            Conn::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Unix(s) => s.write(buf),
            Conn::Tcp(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Unix(s) => s.flush(),
            Conn::Tcp(s) => s.flush(),
        }
    }
}

/// What the event loop gets back from one wait.
pub enum Event {
    /// A pushed `receive` (or other) notification.
    Notification(Value),
    /// Nothing arrived within the tick; time to run periodic work.
    Idle,
}

/// How long a call waits for its response. A group send fans out to every
/// member inside signal-cli, so this is generous.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Rpc {
    conn: Conn,
    /// Bytes read but not yet terminated by a newline. Survives read timeouts,
    /// so a line split across two reads is never lost.
    buf: Vec<u8>,
    pending: VecDeque<crate::crypto::Private>,
    next_id: u64,
    tick: Duration,
}

impl Rpc {
    /// `tick` is the read timeout: the longest `next_event` blocks before
    /// returning `Event::Idle`.
    pub fn connect(endpoint: &Endpoint, tick: Duration) -> Result<Self, String> {
        let conn = match endpoint {
            Endpoint::Unix(path) => Conn::Unix(
                UnixStream::connect(path).map_err(|e| format!("connect {}: {}", endpoint, e))?,
            ),
            Endpoint::Tcp(addr) => Conn::Tcp(
                TcpStream::connect(addr).map_err(|e| format!("connect {}: {}", endpoint, e))?,
            ),
        };
        conn.set_read_timeout(tick).map_err(|e| e.to_string())?;
        Ok(Rpc {
            conn,
            buf: Vec::new(),
            pending: VecDeque::new(),
            next_id: 1,
            tick,
        })
    }

    /// Call `method` with `params`, a JSON object (or `Value::Null` for none).
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = json!({"jsonrpc": "2.0", "method": method, "id": id});
        if !params.is_null() {
            request["params"] = params;
        }
        let line = Zeroizing::new(request.to_string() + "\n");
        drop(request);
        self.conn
            .write_all(line.as_bytes())
            .and_then(|_| self.conn.flush())
            .map_err(|e| format!("write {}: {}", method, e))?;
        drop(line);

        let deadline = Instant::now() + CALL_TIMEOUT;
        loop {
            let Some(msg) = self.read_message()? else {
                if Instant::now() >= deadline {
                    return Err(format!("{}: no response after {:?}", method, CALL_TIMEOUT));
                }
                continue;
            };
            if msg["id"].as_u64() == Some(id) {
                let err = &msg["error"];
                if !err.is_null() {
                    let text = err["message"].as_str().unwrap_or("unknown error");
                    return Err(format!("{}: {}", method, text));
                }
                return Ok(msg["result"].clone());
            }
            if !msg["method"].is_null() {
                self.pending.push_back(crate::crypto::Private::new(&msg));
            }
            // Anything else is a stale response to a call that already timed out.
        }
    }

    /// The next notification, or `Idle` once the read timeout passes.
    pub fn next_event(&mut self) -> Result<Event, String> {
        if let Some(msg) = self.pending.pop_front() {
            return Ok(Event::Notification(msg.read()));
        }
        loop {
            match self.read_message()? {
                None => return Ok(Event::Idle),
                Some(msg) if !msg["method"].is_null() => {
                    return Ok(Event::Notification(msg));
                }
                Some(_) => continue, // stale response
            }
        }
    }

    /// Drain an already-arrived event without waiting a full tick. The normal timeout is
    /// restored even when reading fails, so periodic waits behave exactly as before.
    pub fn next_event_now(&mut self) -> Result<Event, String> {
        self.conn
            .set_read_timeout(Duration::from_millis(1))
            .map_err(|e| e.to_string())?;
        let result = self.next_event();
        let restored = self
            .conn
            .set_read_timeout(self.tick)
            .map_err(|e| e.to_string());
        match (result, restored) {
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
            (Ok(event), Ok(())) => Ok(event),
        }
    }

    /// One complete JSON line, or None if the read timed out first.
    fn read_message(&mut self) -> Result<Option<Value>, String> {
        loop {
            if let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
                let line = &self.buf[..nl];
                let parsed = (!line.iter().all(u8::is_ascii_whitespace))
                    .then(|| serde_json::from_slice(line));
                let remaining = self.buf.len() - nl - 1;
                self.buf.copy_within(nl + 1.., 0);
                self.buf[remaining..].zeroize();
                self.buf.truncate(remaining);
                let Some(parsed) = parsed else {
                    continue;
                };
                match parsed {
                    Ok(v) => return Ok(Some(v)),
                    // Never log the line itself: it may be a message
                    Err(e) => {
                        eprintln!("Ignoring malformed line from signal-cli ({})", e);
                        continue;
                    }
                }
            }
            let mut chunk = [0u8; 65536];
            match self.conn.read(&mut chunk) {
                Ok(0) => return Err("signal-cli closed the connection".to_string()),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    chunk[..n].zeroize();
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(None)
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("read from signal-cli: {}", e)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn sock_path(tag: &str) -> String {
        let p =
            std::env::temp_dir().join(format!("crawly-rpc-{}-{}.sock", tag, std::process::id()));
        let _ = std::fs::remove_file(&p);
        p.to_string_lossy().into_owned()
    }

    /// The daemon may push notifications between a request and its response.
    #[test]
    fn test_call_queues_interleaved_notifications() {
        let path = sock_path("interleave");
        let listener = UnixListener::bind(&path).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut lines = BufReader::new(stream).lines();
            let req: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(req["method"].as_str(), Some("send"));
            assert_eq!(req["params"]["groupId"].as_str(), Some("g=="));
            let id = req["id"].as_i64().unwrap();
            // A notification, then the response split across two writes.
            w.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"receive\",\"params\":{\"n\":1}}\n")
                .unwrap();
            let res = format!(
                r#"{{"jsonrpc":"2.0","result":{{"timestamp":42}},"id":{}}}"#,
                id
            );
            let (a, b) = res.split_at(10);
            w.write_all(a.as_bytes()).unwrap();
            w.flush().unwrap();
            thread::sleep(Duration::from_millis(80));
            w.write_all(format!("{}\n", b).as_bytes()).unwrap();
            // Hold the connection open until the client has checked for idle.
            let _ = done_rx.recv();
        });

        let mut rpc =
            Rpc::connect(&Endpoint::Unix(path.clone()), Duration::from_millis(20)).unwrap();
        let res = rpc
            .call("send", json!({"groupId": "g==", "message": "hi"}))
            .unwrap();
        assert_eq!(res["timestamp"].as_i64(), Some(42));
        match rpc.next_event().unwrap() {
            Event::Notification(n) => assert_eq!(n["params"]["n"].as_i64(), Some(1)),
            Event::Idle => panic!("queued notification was lost"),
        }
        assert!(matches!(rpc.next_event().unwrap(), Event::Idle));
        done_tx.send(()).unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_call_surfaces_rpc_error() {
        let path = sock_path("error");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut lines = BufReader::new(stream).lines();
            let req: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            let id = req["id"].as_i64().unwrap();
            let res = format!(
                r#"{{"jsonrpc":"2.0","error":{{"code":-1,"message":"Invalid group id"}},"id":{}}}"#,
                id
            );
            w.write_all(format!("{}\n", res).as_bytes()).unwrap();
        });
        let mut rpc =
            Rpc::connect(&Endpoint::Unix(path.clone()), Duration::from_millis(20)).unwrap();
        let err = rpc.call("send", json!({"groupId": "x"})).unwrap_err();
        assert!(err.contains("Invalid group id"), "{}", err);
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_closed_socket_is_an_error_and_garbage_is_skipped() {
        let path = sock_path("closed");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(b"not json\n{\"method\":\"receive\"}\n")
                .unwrap();
        });
        let mut rpc =
            Rpc::connect(&Endpoint::Unix(path.clone()), Duration::from_millis(200)).unwrap();
        server.join().unwrap();
        assert!(matches!(rpc.next_event().unwrap(), Event::Notification(_)));
        assert!(rpc.next_event().is_err());
        let _ = std::fs::remove_file(&path);
    }
}
