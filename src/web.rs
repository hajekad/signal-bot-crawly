//! Reading a web page for the model: fetch it (public addresses only, redirects checked hop by
//! hop) and boil the HTML down to readable text, keeping the title, description and any
//! JSON-LD data (where listings and shops put prices and specs).

use regex::Regex;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::OnceLock;
use std::time::Duration;

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 6;
const MAX_TEXT_CHARS: usize = 14000;
/// A common browser's identity: many sites refuse obvious bots outright.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0";

/// The readable text of `url`, or why it couldn't be read.
pub fn read_page(url: &str) -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(25)))
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .build()
        .into();
    let mut current = url.trim().to_string();
    for _ in 0..=MAX_REDIRECTS {
        check_public(&current)?;
        let mut resp = agent
            .get(&current)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5",
            )
            .header("Accept-Language", "en,cs;q=0.8,de;q=0.7")
            .call()
            .map_err(|e| format!("could not load the page ({})", e))?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("a redirect without a target")?;
            current = join_url(&current, location);
            continue;
        }
        if status == 403 || status == 429 || status == 503 {
            return Err(format!(
                "the site refused (HTTP {}); it blocks automated visitors",
                status
            ));
        }
        if !(200..300).contains(&status) {
            return Err(format!("HTTP {}", status));
        }
        let kind = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        let textual = kind.is_empty()
            || kind.contains("html")
            || kind.contains("text/")
            || kind.contains("json")
            || kind.contains("xml");
        if !textual {
            return Err(format!("not a web page ({})", kind));
        }
        let mut bytes = Vec::new();
        resp.body_mut()
            .with_config()
            .limit(MAX_BYTES)
            .reader()
            .read_to_end(&mut bytes)
            .map_err(|e| format!("reading the page failed ({})", e))?;
        let body = String::from_utf8_lossy(&bytes);
        let text = if kind.contains("html") || looks_like_html(&body) {
            html_to_text(&body)
        } else {
            collapse(&body)
        };
        let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
        if text.trim().is_empty() {
            return Err("the page has no readable text (it may need JavaScript)".to_string());
        }
        return Ok(if current != url.trim() {
            format!("(Opened {})\n{}", current, text)
        } else {
            text
        });
    }
    Err("too many redirects".to_string())
}

/// Only http(s) to public addresses: the model must not reach the bot's own services on
/// loopback or the private network through this.
fn check_public(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .map(|r| (r, 443))
        .or_else(|| url.strip_prefix("http://").map(|r| (r, 80)));
    let Some((rest, default_port)) = rest else {
        return Err("only http and https links can be opened".to_string());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6.split_once(']').ok_or("bad address")?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        (h.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
                (h.to_string(), p.parse().map_err(|_| "bad port")?)
            }
            _ => (authority.to_string(), default_port),
        }
    };
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") || host.ends_with(".local") {
        return Err("that address isn't on the public internet".to_string());
    }
    let addrs: Vec<IpAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|_| "the site's name doesn't resolve".to_string())?
        .map(|a| a.ip())
        .collect();
    if addrs.is_empty() || addrs.iter().any(|ip| !is_public(ip)) {
        return Err("that address isn't on the public internet".to_string());
    }
    Ok(())
}

fn is_public(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1])) // CGNAT, incl. Mullvad's 10.64/100.64
                || o[0] >= 224)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(&IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link local
                || (s[0] & 0xff00) == 0xff00) // multicast
        }
    }
}

/// `location` resolved against `base`.
fn join_url(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    let scheme_end = base.find("://").map(|i| i + 3).unwrap_or(0);
    let origin_end = base[scheme_end..]
        .find('/')
        .map(|i| scheme_end + i)
        .unwrap_or(base.len());
    if let Some(rest) = location.strip_prefix("//") {
        let scheme = &base[..scheme_end];
        return format!("{}{}", scheme, rest);
    }
    if location.starts_with('/') {
        return format!("{}{}", &base[..origin_end], location);
    }
    let dir_end = base
        .rfind('/')
        .filter(|&i| i >= origin_end)
        .unwrap_or(origin_end);
    format!("{}/{}", &base[..dir_end], location)
}

fn looks_like_html(s: &str) -> bool {
    let head: String = s.chars().take(500).collect::<String>().to_lowercase();
    head.contains("<html") || head.contains("<!doctype html")
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

/// Title, description, JSON-LD and the visible text of an HTML page.
pub fn html_to_text(html: &str) -> String {
    static TITLE: OnceLock<Regex> = OnceLock::new();
    static META: OnceLock<Regex> = OnceLock::new();
    static LDJSON: OnceLock<Regex> = OnceLock::new();
    static DROP: OnceLock<Regex> = OnceLock::new();
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    static BREAK: OnceLock<Regex> = OnceLock::new();
    static CELL: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();

    let mut out = Vec::new();
    if let Some(c) = re(&TITLE, r"(?is)<title[^>]*>(.*?)</title>").captures(html) {
        out.push(format!("Title: {}", collapse(&decode_entities(&c[1]))));
    }
    for c in re(
        &META,
        r#"(?is)<meta\s[^>]*(?:name|property)\s*=\s*["'](?:description|og:description|og:title)["'][^>]*content\s*=\s*["']([^"']*)["']"#,
    )
    .captures_iter(html)
    {
        let d = collapse(&decode_entities(&c[1]));
        if !d.is_empty() && !out.iter().any(|o| o.contains(&d)) {
            out.push(format!("Description: {}", d));
        }
    }
    let lds: Vec<String> = re(
        &LDJSON,
        r#"(?is)<script[^>]*type\s*=\s*["']application/ld\+json["'][^>]*>(.*?)</script>"#,
    )
    .captures_iter(html)
    .map(|c| collapse(&c[1]))
    .filter(|j| !j.is_empty())
    .collect();
    if !lds.is_empty() {
        let joined: String = lds.join("\n").chars().take(5000).collect();
        out.push(format!("Structured data: {}", joined));
    }

    let body = re(&COMMENT, r"(?s)<!--.*?-->").replace_all(html, " ");
    let body = re(
        &DROP,
        r"(?is)<(script|style|noscript|svg|template|head|iframe|canvas)\b[^>]*>.*?</(script|style|noscript|svg|template|head|iframe|canvas)\s*>",
    )
    .replace_all(&body, " ");
    let body = re(
        &BREAK,
        r"(?i)<(br|/p|/div|/li|/h[1-6]|/tr|/section|/article|/header|/footer|/ul|/ol|/dl|/dt|/dd|/table|/blockquote|hr)\b[^>]*>",
    )
    .replace_all(&body, "\n");
    let body = re(&CELL, r"(?i)</t[dh]\s*>").replace_all(&body, " | ");
    let body = re(&TAG, r"(?s)<[^>]*>").replace_all(&body, " ");
    let text = decode_entities(&body);
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = collapse(line);
        if line.is_empty() || line == "|" {
            continue;
        }
        if lines.last() != Some(&line) {
            lines.push(line);
        }
    }
    out.push(lines.join("\n"));
    out.join("\n\n")
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entities(s: &str) -> String {
    static ENT: OnceLock<Regex> = OnceLock::new();
    re(&ENT, r"&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[a-zA-Z]{2,8});")
        .replace_all(s, |c: &regex::Captures| {
            let e = &c[1];
            let code = if let Some(hex) = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok()
            } else if let Some(dec) = e.strip_prefix('#') {
                dec.parse().ok()
            } else {
                None
            };
            if let Some(ch) = code.and_then(char::from_u32) {
                return ch.to_string();
            }
            match e {
                "amp" => "&",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                "apos" => "'",
                "nbsp" => " ",
                "euro" => "€",
                "ndash" => "–",
                "mdash" => "—",
                "hellip" => "…",
                "copy" => "©",
                "reg" => "®",
                "deg" => "°",
                "times" => "×",
                _ => return c[0].to_string(),
            }
            .to_string()
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_html_to_text_keeps_content_and_data() {
        let html = r#"<!doctype html><html><head><title>Saab 9-3 2.0T &amp; more</title>
            <meta name="description" content="Cabrio, 150 PS">
            <style>.x{color:red}</style></head><body>
            <script>var tracking = 1;</script>
            <script type="application/ld+json">{"@type":"Car","offers":{"price":"4990"}}</script>
            <nav>Menu</nav><h1>Saab 9-3</h1><p>Kilometerstand: 160&nbsp;000 km</p>
            <table><tr><td>Preis</td><td>4.990 &euro;</td></tr></table></body></html>"#;
        let t = html_to_text(html);
        assert!(t.contains("Title: Saab 9-3 2.0T & more"), "{}", t);
        assert!(t.contains("Description: Cabrio, 150 PS"));
        assert!(t.contains(r#""price":"4990""#));
        assert!(t.contains("Kilometerstand: 160 000 km"));
        assert!(t.contains("Preis | 4.990 €"));
        assert!(!t.contains("tracking") && !t.contains("color:red"));
    }

    #[test]
    fn test_only_public_addresses() {
        for bad in [
            "http://127.0.0.1:3000/api",
            "http://localhost:8080/",
            "http://[::1]/",
            "http://10.64.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data",
            "file:///etc/passwd",
            "http://user@127.0.0.1/",
        ] {
            assert!(check_public(bad).is_err(), "{} should be refused", bad);
        }
        assert!(is_public(&"1.1.1.1".parse().unwrap()));
        assert!(!is_public(&"::ffff:127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn test_redirect_targets() {
        assert_eq!(join_url("https://a.cz/x/y?z", "/b"), "https://a.cz/b");
        assert_eq!(join_url("https://a.cz/x/y", "c"), "https://a.cz/x/c");
        assert_eq!(join_url("https://a.cz/x", "//b.de/q"), "https://b.de/q");
        assert_eq!(join_url("https://a.cz", "https://c.at/"), "https://c.at/");
    }
}

#[cfg(test)]
mod live {
    /// `CRAWLY_URL=... cargo test --bin signal-bot-crawly -- --ignored web_live --nocapture`
    #[test]
    #[ignore]
    fn web_live_read() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        for url in std::env::var("CRAWLY_URL")
            .unwrap_or_default()
            .split_whitespace()
        {
            match super::read_page(url) {
                Ok(t) => println!(
                    "OK {} chars: {}",
                    t.len(),
                    t.chars().take(300).collect::<String>().replace('\n', " / ")
                ),
                Err(e) => println!("ERR {}", e),
            }
        }
    }
}
