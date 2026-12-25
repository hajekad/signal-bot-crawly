//! Minimal loopback Open WebUI endpoint shared by the process-level tests.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
};

pub fn respond(mut s: TcpStream, infer: impl FnOnce(&Value) -> Value) {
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
        let size = headers
            .iter()
            .find_map(|h| h.strip_prefix("Content-Length: "))
            .unwrap();
        let mut bytes = vec![0; size.parse().unwrap()];
        r.read_exact(&mut bytes).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["provider"],
            json!({"zdr":true, "data_collection":"deny"})
        );
        json!({"choices":[{"message":infer(&body)}]})
    } else {
        assert!(headers[0].starts_with("GET "));
        json!([])
    }
    .to_string();
    write!(
        s,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.len(),
        reply
    )
    .unwrap();
}
