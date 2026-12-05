//! Slack messages: parsing, fingerprints, and text for display (docs/DESIGN.md
//! chapter 6 and 7.3). Everything other people wrote goes through `clean`.

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::handles::{self, Record};
use crate::names::Names;
use crate::token::mask;

const CUT: usize = 1000;
const CUT_ATTACHMENT: usize = 200;

#[derive(Debug, Clone)]
pub struct File {
    pub id: String,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub channel: String,
    pub ts: String,
    /// The parent, when this is a reply.
    pub thread: Option<String>,
    pub user: Option<String>,
    /// The name a bot posted under.
    pub bot_name: Option<String>,
    pub replies: u64,
    pub reactions: Vec<(String, u64)>,
    pub files: Vec<File>,
    pub fingerprint: u64,
    /// Filled in when a handle is issued.
    pub number: Option<u64>,
    pub hit: bool,
    pub raw: Value,
}

fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub fn valid_ts(ts: &str) -> bool {
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    ts.split_once('.').is_some_and(|(a, b)| digits(a) && digits(b) && a.len() == 10 && b.len() == 6)
}

impl Message {
    pub fn parse(channel: &str, raw: &Value) -> Result<Message> {
        let ts = raw["ts"].as_str().filter(|ts| valid_ts(ts));
        let ts = ts.ok_or_else(|| Error::Network("Slack sent a message without a timestamp".into()))?;
        let thread = string(&raw["thread_ts"]).filter(|t| t != ts && valid_ts(t));
        let file = |f: &Value| {
            let name = string(&f["name"]).or_else(|| string(&f["title"])).unwrap_or_else(|| "file".into());
            Some(File { id: string(&f["id"])?, name, size: f["size"].as_u64().unwrap_or(0) })
        };
        Ok(Message {
            channel: channel.to_string(),
            ts: ts.to_string(),
            thread,
            user: string(&raw["user"]),
            bot_name: string(&raw["username"]).or_else(|| string(&raw["bot_profile"]["name"])),
            replies: raw["reply_count"].as_u64().unwrap_or(0),
            reactions: list(&raw["reactions"])
                .iter()
                .filter_map(|r| Some((string(&r["name"])?, r["count"].as_u64().unwrap_or(1))))
                .collect(),
            files: list(&raw["files"]).iter().filter_map(file).collect(),
            fingerprint: fingerprint(raw),
            number: None,
            hit: false,
            raw: raw.clone(),
        })
    }

    pub fn record(&self, team: &str, user: &str) -> Record {
        Record {
            team: team.to_string(),
            user: user.to_string(),
            channel: self.channel.clone(),
            ts: self.ts.clone(),
            thread: self.thread.clone(),
            fingerprint: self.fingerprint,
        }
    }

    /// What the user types to refer to this message.
    pub fn id(&self) -> String {
        self.number.and_then(handles::encode).unwrap_or_else(|| format!("{}:{}", self.channel, self.ts))
    }

    pub fn author(&self, names: &Names) -> String {
        let known = self.user.as_deref().and_then(|id| names.user(id));
        known
            .or_else(|| self.bot_name.as_deref().and_then(clean_name))
            .or_else(|| self.user.clone())
            .unwrap_or_else(|| "unknown".into())
    }

    /// The text for display and how many characters were left out.
    pub fn body(&self, names: &Names, full: bool) -> (String, usize) {
        let painter = Painter { names };
        let blocks = list(&self.raw["blocks"]);
        let mut text = if blocks.is_empty() {
            painter.mrkdwn(self.raw["text"].as_str().unwrap_or_default())
        } else {
            painter.blocks(blocks)
        };
        for attachment in list(&self.raw["attachments"]) {
            let shown = painter.attachment(attachment);
            let (shown, cut) = shorten(shown.trim(), if full { usize::MAX } else { CUT_ATTACHMENT });
            if !shown.is_empty() {
                newline(&mut text);
                text.push_str("(attachment) ");
                text.push_str(&shown);
                if cut > 0 {
                    text.push_str("...");
                }
            }
        }
        shorten(clean(&text).trim_end(), if full { usize::MAX } else { CUT })
    }
}

fn shorten(text: &str, limit: usize) -> (String, usize) {
    match text.char_indices().nth(limit) {
        Some((end, _)) => (text[..end].to_string(), text[end..].chars().count()),
        None => (text.to_string(), 0),
    }
}

// ------------------------------------------------------------- fingerprint

/// A hash of what the reader saw. Link previews are added later by Slack and
/// carry `from_url`, so they are left out. Object keys are sorted by `serde_json`.
pub fn fingerprint(raw: &Value) -> u64 {
    let mut content = if list(&raw["blocks"]).is_empty() {
        json!(raw["text"].as_str().unwrap_or_default())
    } else {
        raw["blocks"].clone()
    };
    drop_block_ids(&mut content);
    let attachments: Vec<Value> = list(&raw["attachments"])
        .iter()
        .filter(|a| a.get("from_url").is_none())
        .map(|a| {
            let mut a = a.clone();
            if let Some(fields) = a.as_object_mut() {
                fields.remove("id");
            }
            drop_block_ids(&mut a);
            a
        })
        .collect();
    let files: Vec<&Value> = list(&raw["files"]).iter().map(|f| &f["id"]).collect();
    handles::fnv1a(json!([1, content, attachments, files]).to_string().as_bytes())
}

fn drop_block_ids(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.remove("block_id");
            fields.values_mut().for_each(drop_block_ids);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_block_ids),
        _ => {}
    }
}

// ---------------------------------------------------------------- cleaning

/// Makes text safe to print: no control characters, no hidden or reordering
/// characters, no tokens. Every kind of line break becomes `\n`.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{85}' | '\u{2028}' | '\u{2029}' => out.push('\n'),
            '\t' => out.push('\t'),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{e0000}'..='\u{e007f}' => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    mask(&out)
}

/// One line, for places where the CLI writes the rest of the line.
pub fn clean_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Names must not look like the punctuation of a message line or of a mention.
pub fn clean_name(text: &str) -> Option<String> {
    let name = clean_line(&text.replace([':', '[', ']', '<', '>', '|'], " "));
    Some(name).filter(|n| !n.is_empty())
}

/// Only lines written by the CLI start at the left edge.
pub fn indent(text: &str) -> String {
    text.replace('\n', "\n ")
}

// ------------------------------------------------------------------ blocks

fn newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Typed characters must not turn into a mention when they are quoted in a post.
fn plain(text: &str) -> String {
    text.replace("<@", "&lt;@").replace("<#", "&lt;#").replace("<!", "&lt;!")
}

/// Puts Markdown marks inside the surrounding spaces, where they work.
fn wrap(text: &str, mark: &str) -> String {
    let inner = text.trim();
    if inner.is_empty() {
        return text.to_string();
    }
    let start = text.len() - text.trim_start().len();
    format!("{}{mark}{inner}{mark}{}", &text[..start], &text[start + inner.len()..])
}

struct Painter<'a> {
    names: &'a Names,
}

impl Painter<'_> {
    fn blocks(&self, blocks: &[Value]) -> String {
        let mut out = String::new();
        for block in blocks {
            newline(&mut out);
            out.push_str(&self.block(block));
        }
        out
    }

    fn block(&self, block: &Value) -> String {
        let kind = block["type"].as_str().unwrap_or("unknown");
        let shown = match kind {
            "rich_text" => self.rich_text(list(&block["elements"])),
            "header" => format!("# {}", self.text(&block["text"])),
            "divider" => "---".into(),
            "section" => {
                let mut out = self.text(&block["text"]);
                for field in list(&block["fields"]) {
                    newline(&mut out);
                    out.push_str(&self.text(field));
                }
                out
            }
            "context" => {
                let parts = list(&block["elements"]).iter().map(|e| self.text(e));
                parts.filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ")
            }
            "markdown" => block["text"].as_str().unwrap_or_default().to_string(),
            "table" => self.table(list(&block["rows"])),
            _ => String::new(),
        };
        if !shown.is_empty() {
            return shown;
        }
        let mut found = Vec::new();
        self.any_text(block, &mut found);
        let found = found.join(" ");
        if found.is_empty() { format!("(block: {kind})") } else { format!("({kind}: {found})") }
    }

    /// A text object, or an image inside a context block.
    fn text(&self, object: &Value) -> String {
        let text = object["text"].as_str();
        match (object["type"].as_str(), text) {
            (Some("mrkdwn"), Some(text)) => self.mrkdwn(text),
            (_, Some(text)) => plain(text),
            (Some("image"), _) => format!("({})", plain(object["alt_text"].as_str().unwrap_or("image"))),
            _ => String::new(),
        }
    }

    /// Text of block types this version does not know.
    fn any_text(&self, value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    match value {
                        Value::String(s) if matches!(key.as_str(), "text" | "alt_text" | "title") => {
                            out.push(plain(s));
                        }
                        _ => self.any_text(value, out),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|v| self.any_text(v, out)),
            _ => {}
        }
    }

    fn table(&self, rows: &[Value]) -> String {
        let cell = |cell: &Value| {
            let text = match cell["type"].as_str() {
                Some("rich_text") => self.rich_text(list(&cell["elements"])),
                _ => self.text(cell),
            };
            text.replace('\n', " ").replace('|', "\\|")
        };
        let mut out = String::new();
        for (i, row) in rows.iter().enumerate() {
            let cells: Vec<String> = list(row).iter().map(cell).collect();
            newline(&mut out);
            out.push_str(&format!("| {} |", cells.join(" | ")));
            if i == 0 {
                out.push_str(&format!("\n|{}", "---|".repeat(cells.len())));
            }
        }
        out
    }

    fn rich_text(&self, elements: &[Value]) -> String {
        let mut out = String::new();
        for element in elements {
            newline(&mut out);
            let children = list(&element["elements"]);
            match element["type"].as_str() {
                Some("rich_text_list") => {
                    let pad = "  ".repeat(element["indent"].as_u64().unwrap_or(0).min(8) as usize);
                    let first = element["offset"].as_u64().unwrap_or(0).saturating_add(1);
                    for (i, item) in children.iter().enumerate() {
                        newline(&mut out);
                        let mark = match element["style"].as_str() {
                            Some("ordered") => format!("{}. ", first.saturating_add(i as u64)),
                            _ => "- ".into(),
                        };
                        let text = self.inline(list(&item["elements"]));
                        let hang = format!("\n{pad}{}", " ".repeat(mark.len()));
                        out.push_str(&format!("{pad}{mark}{}", text.trim_end().replace('\n', &hang)));
                    }
                }
                Some("rich_text_quote") => {
                    let text = self.inline(children);
                    out.push_str(&format!("> {}", text.trim_end().replace('\n', "\n> ")));
                }
                Some("rich_text_preformatted") => {
                    let text: String = children.iter().map(raw_text).collect();
                    out.push_str(&format!("```\n{}\n```", text.trim_end_matches('\n')));
                }
                _ => out.push_str(&self.inline(children)),
            }
        }
        out
    }

    fn inline(&self, elements: &[Value]) -> String {
        elements.iter().map(|e| self.element(e)).collect()
    }

    fn element(&self, e: &Value) -> String {
        let text = e["text"].as_str().unwrap_or_default();
        let style = &e["style"];
        let mut shown = match e["type"].as_str().unwrap_or_default() {
            "text" if style["code"] == true => wrap(text, "`"),
            "text" => plain(text),
            "link" => {
                let url = e["url"].as_str().unwrap_or_default();
                if text.is_empty() || text == url {
                    url.to_string()
                } else {
                    format!("[{}]({url})", plain(text))
                }
            }
            "emoji" => format!(":{}:", e["name"].as_str().unwrap_or_default()),
            "user" => self.names.mention(e["user_id"].as_str().unwrap_or_default()),
            "channel" => self.names.channel_mention(e["channel_id"].as_str().unwrap_or_default()),
            "broadcast" => format!("<!{}>", e["range"].as_str().unwrap_or("channel")),
            "usergroup" => format!("<!subteam^{}>", e["usergroup_id"].as_str().unwrap_or_default()),
            "date" => plain(e["fallback"].as_str().unwrap_or_default()),
            "color" => e["value"].as_str().unwrap_or_default().to_string(),
            _ => raw_text(e),
        };
        for (name, mark) in [("strike", "~~"), ("italic", "_"), ("bold", "**")] {
            if style[name] == true {
                shown = wrap(&shown, mark);
            }
        }
        shown
    }

    /// Slack's older markup: entities, `<@U1>`, `<#C1|name>` and `<url|label>`.
    fn mrkdwn(&self, text: &str) -> String {
        let decode = |s: &str| s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
        let mut out = String::new();
        let mut rest = text;
        while let Some(start) = rest.find('<') {
            out.push_str(&plain(&decode(&rest[..start])));
            let Some(length) = rest[start..].find('>') else {
                rest = &rest[start..];
                out.push_str(&plain(&decode(rest)));
                return out;
            };
            let inner = &rest[start + 1..start + length];
            rest = &rest[start + length + 1..];
            let (target, label) = inner.split_once('|').unwrap_or((inner, ""));
            let label = plain(&decode(label));
            out.push_str(&match target.as_bytes().first() {
                Some(b'@') => self.names.mention(&target[1..]),
                Some(b'#') => self.names.channel_mention(&target[1..]),
                Some(b'!') if target.starts_with("!date") => label,
                Some(b'!') => format!("<{target}>"),
                _ => {
                    let url = decode(target);
                    let short = url.trim_start_matches("mailto:").trim_start_matches("tel:");
                    if label.is_empty() || label == short {
                        short.to_string()
                    } else {
                        format!("[{label}]({url})")
                    }
                }
            });
        }
        out.push_str(&plain(&decode(rest)));
        out
    }

    fn attachment(&self, a: &Value) -> String {
        let mut parts = Vec::new();
        let mut add = |text: String| {
            if !text.trim().is_empty() && !parts.contains(&text) {
                parts.push(text);
            }
        };
        add(self.mrkdwn(a["pretext"].as_str().unwrap_or_default()));
        add(self.mrkdwn(a["author_name"].as_str().unwrap_or_default()));
        add(self.mrkdwn(a["title"].as_str().unwrap_or_default()));
        let blocks = list(&a["blocks"]);
        add(match a["text"].as_str().filter(|t| !t.is_empty()) {
            Some(text) => self.mrkdwn(text),
            None => self.blocks(blocks),
        });
        for field in list(&a["fields"]) {
            let part = |key: &str| self.mrkdwn(field[key].as_str().unwrap_or_default());
            add(format!("{}: {}", part("title"), part("value")));
        }
        if parts.is_empty() {
            return self.mrkdwn(a["fallback"].as_str().unwrap_or_default());
        }
        parts.join("\n")
    }
}

fn raw_text(element: &Value) -> String {
    let text = element["text"].as_str().filter(|t| !t.is_empty());
    text.or(element["url"].as_str()).unwrap_or_default().to_string()
}

// ------------------------------------------------------------ substitution

/// Replaces the only occurrence of `old` inside one text element and leaves every
/// other part of the blocks as it was (docs/DESIGN.md 8.2).
pub fn substitute(raw: &Value, old: &str, new: &str) -> Result<Value> {
    let refuse = |m: String| Err(Error::Target(m, Vec::new()));
    let blocks = list(&raw["blocks"]);
    let kinds: Vec<&str> = blocks.iter().map(|b| b["type"].as_str().unwrap_or("unknown")).collect();
    if kinds.is_empty() {
        return refuse("--sub does not work on this old-style message; replace the whole text".into());
    }
    if let Some(kind) = kinds.iter().find(|k| !matches!(**k, "rich_text" | "header" | "divider")) {
        return refuse(format!("--sub cannot keep a {} block; replace the whole text", clean_line(kind)));
    }
    let mut edited = raw["blocks"].clone();
    let mut texts = Vec::new();
    leaves(&mut edited, &mut texts);
    let count: usize = texts.iter().map(|t| occurrences(t, old)).sum();
    if count > 1 {
        return refuse(format!("OLD appears {count} times; make it longer"));
    }
    if count == 0 {
        let all: String = texts.iter().map(|t| t.as_str()).collect();
        return refuse(if all.contains(old) {
            "OLD crosses a formatting boundary; use only text with the same formatting".into()
        } else {
            "OLD was not found. Write it without formatting marks such as ** or `".into()
        });
    }
    for text in texts {
        if text.contains(old) {
            let replaced = text.replacen(old, new, 1);
            if replaced.is_empty() {
                return refuse("this would leave an empty element; replace the whole text".into());
            }
            *text = replaced;
        }
    }
    Ok(edited)
}

/// Counts overlapping matches too: "aa" is in "aaa" twice.
fn occurrences(text: &str, old: &str) -> usize {
    text.char_indices().filter(|(i, _)| text[*i..].starts_with(old)).count()
}

/// The text of `text` elements and of headers. Link labels are not touched,
/// because a label may be the URL itself.
fn leaves<'a>(value: &'a mut Value, out: &mut Vec<&'a mut String>) {
    match value {
        Value::Object(fields) => {
            let kind = fields.get("type").and_then(Value::as_str);
            let leaf = matches!(kind, Some("text" | "plain_text"));
            for (key, value) in fields.iter_mut() {
                if let Value::String(text) = value {
                    if leaf && key == "text" {
                        out.push(text);
                    }
                } else {
                    leaves(value, out);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| leaves(v, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(raw: Value) -> Message {
        let mut raw = raw;
        raw["ts"] = json!("1733351234.567890");
        Message::parse("C1", &raw).unwrap()
    }

    fn show(raw: Value) -> String {
        let names =
            Names::sample(&[("U1", "sato"), ("U2", "tanaka"), ("U3", "tanaka")], &[("C9", "general")]);
        message(raw).body(&names, false).0
    }

    fn rich(elements: Value) -> Value {
        json!({"blocks": [{"type": "rich_text", "block_id": "x", "elements": elements}]})
    }

    fn section(elements: Value) -> Value {
        rich(json!([{"type": "rich_text_section", "elements": elements}]))
    }

    #[test]
    fn renders_rich_text() {
        assert_eq!(
            show(section(json!([
                {"type": "text", "text": "リリースは"},
                {"type": "text", "text": "明日 ", "style": {"bold": true}},
                {"type": "text", "text": "cargo test", "style": {"code": true}},
                {"type": "text", "text": "旧", "style": {"strike": true, "italic": true}},
                {"type": "user", "user_id": "U1"},
                {"type": "user", "user_id": "U2"},
                {"type": "user", "user_id": "U7"},
                {"type": "channel", "channel_id": "C9"},
                {"type": "broadcast", "range": "here"},
                {"type": "emoji", "name": "tada"},
                {"type": "link", "url": "https://example.com/"},
                {"type": "link", "url": "https://example.com/", "text": "例"},
            ]))),
            "リリースは**明日** `cargo test`_~~旧~~_<@sato><@U2><@U7><#general><!here>:tada:\
             https://example.com/[例](https://example.com/)"
        );
        let item = |t: &str| json!({"type": "rich_text_section", "elements": [{"type": "text", "text": t}]});
        assert_eq!(
            show(rich(json!([
                {"type": "rich_text_section", "elements": [{"type": "text", "text": "手順"}]},
                {"type": "rich_text_list", "style": "ordered", "indent": 0, "elements": [item("a"), item("b\nc")]},
                {"type": "rich_text_list", "style": "bullet", "indent": 1, "elements": [item("d")]},
                {"type": "rich_text_list", "style": "ordered", "indent": 0, "offset": 2, "elements": [item("e")]},
                {"type": "rich_text_quote", "elements": [{"type": "text", "text": "q\nr"}]},
                {"type": "rich_text_preformatted", "elements": [{"type": "text", "text": "x < y\n"}]},
            ]))),
            "手順\n1. a\n2. b\n   c\n  - d\n3. e\n> q\n> r\n```\nx < y\n```"
        );
    }

    #[test]
    fn renders_other_blocks() {
        let cell = |t: &str| json!({"type": "raw_text", "text": t});
        assert_eq!(
            show(json!({"text": "This message contains interactive elements.", "blocks": [
                {"type": "header", "text": {"type": "plain_text", "text": "題"}},
                {"type": "divider"},
                {"type": "section", "text": {"type": "mrkdwn", "text": "*a* &lt;b&gt; <https://e.com|e>"},
                 "fields": [{"type": "plain_text", "text": "f"}]},
                {"type": "context", "elements": [{"type": "image", "alt_text": "icon"}, {"type": "mrkdwn", "text": "c"}]},
                {"type": "table", "rows": [[cell("a"), cell("b|c")], [cell("1"), cell("2")]]},
                {"type": "actions", "elements": [{"type": "button", "text": {"type": "plain_text", "text": "承認"}}]},
                {"type": "mystery"},
            ]})),
            "# 題\n---\n*a* <b> [e](https://e.com)\nf\n(icon) c\n| a | b\\|c |\n|---|---|\n| 1 | 2 |\n\
             (actions: 承認)\n(block: mystery)"
        );
        assert_eq!(
            show(
                json!({"text": "<@U1> &lt;@U1&gt; <#C9|general> <!here> <https://e.com> <mailto:a@e.com|a@e.com> a &amp;lt; <"})
            ),
            "<@sato> &lt;@U1> <#general> <!here> https://e.com a@e.com a &lt; <"
        );
        assert_eq!(
            show(json!({"text": "t", "attachments": [{"title": "題名", "text": "承認前", "fallback": "x"}]})),
            "t\n(attachment) 題名\n承認前"
        );
    }

    #[test]
    fn typed_mentions_stay_text() {
        assert_eq!(
            show(section(json!([{"type": "text", "text": "<!here> <@U1> <#C9>"}]))),
            "&lt;!here> &lt;@U1> &lt;#C9>"
        );
    }

    #[test]
    fn hides_tokens_and_control_characters() {
        let token = crate::token::tests::fake("p", 1);
        let shown = show(json!({"text": format!("a\u{1b}[2J\r\nb\u{2028}c\u{202e}d {token}\u{7}")}));
        assert_eq!(shown, "a\\x1b[2J\nb\nc\\u{202e}d [masked]\\x07");
        assert_eq!(indent("a\nb"), "a\n b");
        assert_eq!(clean_name("a: b]\n[c] <x|y>").unwrap(), "a b c x y");
        assert_eq!(clean_name(" :\n"), None);
    }

    #[test]
    fn cuts_long_text() {
        let long = message(json!({"text": "あ".repeat(1500)}));
        let names = Names::sample(&[], &[]);
        assert_eq!(long.body(&names, false), ("あ".repeat(1000), 500));
        assert_eq!(long.body(&names, true).1, 0);
    }

    #[test]
    fn fingerprint_covers_what_was_shown() {
        let base = || {
            let mut raw = section(json!([{"type": "text", "text": "a"}]));
            raw["files"] = json!([{"id": "F1"}]);
            raw["attachments"] = json!([{"id": 1, "text": "承認前"}]);
            raw
        };
        let same = |change: fn(&mut Value)| {
            let mut other = base();
            change(&mut other);
            fingerprint(&base()) == fingerprint(&other)
        };
        assert!(same(|m| m["blocks"][0]["block_id"] = json!("y")));
        assert!(same(|m| m["text"] = json!("fallback text differs between search and history")));
        assert!(same(|m| m["reply_count"] = json!(5)));
        assert!(same(|m| m["attachments"][0]["id"] = json!(2)));
        assert!(same(|m| {
            let preview = json!({"id": 2, "from_url": "https://e.com", "text": "preview"});
            m["attachments"].as_array_mut().unwrap().push(preview);
        }));
        assert!(!same(|m| m["blocks"][0]["elements"][0]["elements"][0]["text"] = json!("b")));
        assert!(!same(|m| m["blocks"][0]["elements"][0]["elements"][0]["style"] = json!({"bold": true})));
        assert!(!same(|m| m["attachments"][0]["text"] = json!("承認済み")));
        assert!(!same(|m| m["files"] = json!([])));
        // This value is stored on disk, so it must not change between versions.
        assert_eq!(fingerprint(&json!({"text": "a"})), 5_628_633_829_236_135_855);
    }

    #[test]
    fn substitution_changes_one_text_only() {
        let raw = rich(json!([
            {"type": "rich_text_section", "elements": [
                {"type": "text", "text": "明日の "},
                {"type": "text", "text": "10 時", "style": {"bold": true}},
                {"type": "text", "text": " から aaa"},
                {"type": "link", "url": "https://e.com/10", "text": "資料"}]},
            {"type": "rich_text_list", "style": "bullet", "indent": 1, "elements": [
                {"type": "rich_text_section", "elements": [{"type": "text", "text": "項目"}]}]},
        ]));
        let edited = substitute(&raw, "10 時", "11 時").unwrap();
        let mut expected = raw["blocks"].clone();
        expected[0]["elements"][0]["elements"][1]["text"] = json!("11 時");
        assert_eq!(edited, expected);
        let refused = |old: &str, new: &str| match substitute(&raw, old, new) {
            Err(Error::Target(m, _)) => m,
            other => panic!("{other:?}"),
        };
        assert!(refused("12 時", "x").contains("not found"));
        assert!(refused("の 10", "x").contains("boundary"));
        assert!(refused("aa", "x").contains("2 times"));
        assert!(refused("項目", "").contains("empty"));
        assert!(refused("資料", "x").contains("not found"));
        assert!(substitute(&json!({"text": "a"}), "a", "b").is_err());
        assert!(
            substitute(
                &json!({"blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "a"}}]}),
                "a",
                "b"
            )
            .is_err()
        );
    }
}
