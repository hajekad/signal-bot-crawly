//! The small Markdown dialect accepted by Channel sends. Incoming messages
//! are already display text and must not go through this parser.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Bold,
    Italic,
    Strike,
    Spoiler,
    Code,
}

/// Ranges in the rendered body, measured in UTF-16 code units on both wires.
#[derive(Debug)]
pub struct Span {
    pub offset: usize,
    pub length: usize,
    pub style: Style,
}

pub struct FormattedText {
    pub text: String,
    pub spans: Vec<Span>,
}

impl FormattedText {
    pub fn parse(markdown: &str) -> Self {
        let mut text = String::with_capacity(markdown.len());
        let mut spans = Vec::new();
        let mut offset = 0;
        render(markdown, &mut text, &mut offset, &mut spans);
        Self { text, spans }
    }
}

/// Longest delimiters first, so `**` wins over `*`.
const DELIMS: [(&str, Style); 6] = [
    ("**", Style::Bold),
    ("||", Style::Spoiler),
    ("`", Style::Code),
    ("*", Style::Italic),
    ("_", Style::Italic),
    ("~", Style::Strike),
];

fn render(s: &str, out: &mut String, pos16: &mut usize, styles: &mut Vec<Span>) {
    let mut i = 0;
    while i < s.len() {
        let found = DELIMS.iter().find_map(|&(d, style)| {
            s[i..]
                .starts_with(d)
                .then(|| find_close(s, i, d))
                .flatten()
                .map(|close| (d, style, close))
        });
        if let Some((d, style, close)) = found {
            let inner = &s[i + d.len()..close];
            let start = *pos16;
            if style == Style::Code {
                out.push_str(inner);
                *pos16 += inner.encode_utf16().count();
            } else {
                render(inner, out, pos16, styles);
            }
            styles.push(Span {
                offset: start,
                length: *pos16 - start,
                style,
            });
            i = close + d.len();
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        *pos16 += ch.len_utf16();
        i += ch.len_utf8();
    }
}

/// Byte index of the delimiter closing the one at `open`, on the same line.
/// Content must not start or end with whitespace, and the single-character
/// markers must sit at word boundaries, so `2*3*4`, `snake_case_name` and a
/// `* bullet` are left alone.
fn find_close(s: &str, open: usize, d: &str) -> Option<usize> {
    let word_marker = matches!(d, "*" | "_" | "~");
    let after = open + d.len();
    let first = s[after..].chars().next()?;
    if first.is_whitespace() || s[after..].starts_with(d) {
        return None;
    }
    if word_marker
        && s[..open]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
    {
        return None;
    }
    let line_end = s[after..].find('\n').map_or(s.len(), |n| after + n);
    let mut from = after + first.len_utf8();
    while from <= line_end {
        let close = from + s[from..line_end].find(d)?;
        let before_ws = s[..close]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
        let after_alnum = word_marker
            && s[close + d.len()..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        if !before_ws && !after_alnum {
            return Some(close);
        }
        from = close + 1; // delimiters are ASCII, so +1 stays on a char boundary
    }
    None
}
