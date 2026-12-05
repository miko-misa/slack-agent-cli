//! Output (docs/DESIGN.md chapter 6). Everything is collected here and written
//! once at the end, so parallel work never mixes lines.

use std::io::Write;

use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use serde_json::{Value, json};

use crate::error::Error;
use crate::names::Names;
use crate::render::{Message, clean, clean_line, indent};
use crate::target::Candidate;
use crate::token::mask;

pub struct Out {
    pub json: bool,
    zone: TimeZone,
    out: String,
    err: String,
    /// The heading that is in effect: place and date.
    heading: String,
}

/// Where the messages that follow belong.
pub struct Place<'a> {
    pub team: &'a str,
    pub names: &'a Names,
    pub full: bool,
    /// The whole group is one thread, including its parent.
    pub thread: bool,
}

/// Cleans every string of a JSON value before it is written.
fn scrub(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(clean(&s)),
        Value::Array(items) => items.into_iter().map(scrub).collect(),
        Value::Object(fields) => fields.into_iter().map(|(k, v)| (k, scrub(v))).collect(),
        other => other,
    }
}

impl Out {
    pub fn new(json: bool) -> Out {
        Out { json, zone: TimeZone::system(), out: String::new(), err: String::new(), heading: String::new() }
    }

    pub fn zone(&self) -> &TimeZone {
        &self.zone
    }

    /// Prints the heading again before the next message.
    pub fn new_group(&mut self) {
        self.heading.clear();
    }

    /// A line the CLI wrote. Other people's text in it was cleaned before.
    pub fn line(&mut self, text: &str) {
        self.out.push_str(text);
        self.out.push('\n');
    }

    fn row(&mut self, value: Value) {
        self.out.push_str(&scrub(value).to_string());
        self.out.push('\n');
    }

    fn message_json(place: &Place, m: &Message) -> Value {
        let (text, cut) = m.body(place.names, place.full);
        json!({
            "type": "message",
            "id": m.id(),
            "team": place.team,
            "channel": m.channel,
            "channel_name": place.names.place(&m.channel),
            "ts": m.ts,
            "thread_ts": m.thread,
            "user": m.user,
            "user_name": m.author(place.names),
            "me": place.names.is_me(m.user.as_deref()),
            "text": text,
            "replies": m.replies,
            "reactions": m.reactions.iter().map(|(n, c)| json!({"name": n, "count": c})).collect::<Vec<_>>(),
            "files": m.files.iter().map(|f| json!({"id": f.id, "name": clean_line(&f.name), "size": f.size})).collect::<Vec<_>>(),
            "hit": m.hit,
            "cut": cut,
        })
    }

    pub fn message(&mut self, place: &Place, m: &Message) {
        if self.json {
            return self.row(Self::message_json(place, m));
        }
        let time = local(&m.ts, &self.zone);
        let date = match &time {
            Some(t) if t.year() == ZonedDateTime::now().year() => t.strftime("%m-%d").to_string(),
            Some(t) => t.strftime("%Y-%m-%d").to_string(),
            None => String::new(),
        };
        let thread = if place.thread || m.thread.is_some() { " thread" } else { "" };
        let heading = format!("{}{thread} {date}", place.names.place(&m.channel));
        if heading != self.heading {
            self.line(&heading);
            self.heading = heading;
        }
        let clock = time.map_or_else(String::new, |t| t.strftime("%H:%M").to_string());
        let (text, cut) = m.body(place.names, place.full);
        let mut meta = Vec::new();
        if place.names.is_me(m.user.as_deref()) {
            meta.push("me".to_string());
        }
        if m.hit {
            meta.push("hit".to_string());
        }
        if m.replies > 0 {
            meta.push(format!("re{}", m.replies));
        }
        // A reaction is always :name:, so a reaction called me or hit cannot pass for
        // the CLI's own words.
        for (name, count) in &m.reactions {
            let name = clean_line(&name.replace(['[', ']'], " ")).replace(' ', "_");
            meta.push(if *count == 1 { format!(":{name}:") } else { format!(":{name}:*{count}") });
        }
        for file in &m.files {
            let name = clean_line(&file.name.replace([':', '[', ']'], " "));
            meta.push(format!("file {} {name} {}", clean_line(&file.id), size(file.size)));
        }
        if cut > 0 {
            meta.push(format!("cut {cut}"));
        }
        let meta = if meta.is_empty() { String::new() } else { format!(" [{}]", meta.join(" ")) };
        let line = format!("{} {clock} {}{meta}: {}", m.id(), m.author(place.names), indent(&text));
        self.line(line.trim_end());
    }

    pub fn more(&mut self, args: &[String]) {
        if self.json {
            return self.row(json!({"type": "more", "args": args}));
        }
        let quoted: Vec<String> = args.iter().map(|a| quote(a)).collect();
        self.line(&format!("more: {}", quoted.join(" ")));
    }

    pub fn note(&mut self, code: &str, message: &str) {
        if self.json {
            return self.row(json!({"type": "note", "code": code, "message": message}));
        }
        self.line(&format!("note: {}", clean_line(message)));
    }

    pub fn ok(&mut self, m: &Message) {
        if self.json {
            return self.row(json!({"type": "ok", "id": m.id(), "channel": m.channel, "ts": m.ts}));
        }
        self.line(&format!("ok {}", m.id()));
    }

    pub fn done(&mut self, target: &str, channel: &str, ts: &str) {
        if self.json {
            return self.row(json!({"type": "ok", "id": target, "channel": channel, "ts": ts}));
        }
        self.line(&format!("ok {}", clean_line(target)));
    }

    pub fn auth(&mut self, team: &str, user: &str, missing: &[String], note: &str) {
        let (team, user) = (clean_line(team), clean_line(user));
        if self.json {
            return self.row(json!({"type": "auth", "team": team, "user": user, "missing_scopes": missing}));
        }
        self.line(&format!("ok: {user} @ {team}{note}"));
        if !missing.is_empty() {
            self.line(&format!("note: the token lacks these scopes: {}", missing.join(" ")));
        }
    }

    fn candidate_text(&self, c: &Candidate) -> String {
        if self.json {
            let row =
                json!({"type": "candidate", "kind": c.kind, "id": c.id, "name": c.name, "detail": c.detail});
            return scrub(row).to_string();
        }
        let name = if c.kind == "user" { format!("@{}", c.name) } else { c.name.clone() };
        format!("{} {name} {}", c.id, c.detail).trim_end().to_string()
    }

    pub fn candidate(&mut self, c: &Candidate) {
        let text = self.candidate_text(c);
        self.line(&text);
    }

    pub fn error(&mut self, error: &Error, target: Option<&str>, place: Option<&Place>) {
        let current = match (error, place) {
            (Error::Conflict(_, Some(m)), Some(place)) => Some((m, place)),
            _ => None,
        };
        if self.json {
            let row = json!({
                "type": "err",
                "code": error.code(),
                "message": error.message(),
                "outcome": if error.unchanged() { "none" } else { "unknown" },
                "target": target,
                "current": current.map(|(m, place)| Self::message_json(place, m)),
            });
            self.err.push_str(&scrub(row).to_string());
        } else {
            let target = target.map(|t| format!(" {}", clean_line(t))).unwrap_or_default();
            let message = clean_line(error.message());
            self.err.push_str(&format!("err {}{target}: {message}", clean_line(error.code())));
            if let Some((m, place)) = current {
                self.err.push_str(&format!(
                    ". If your change is still right, use {}, which says: {}",
                    m.id(),
                    indent(&m.body(place.names, false).0)
                ));
            }
        }
        self.err.push('\n');
        if let Error::Target(_, candidates) = error {
            for c in candidates {
                let text = self.candidate_text(c);
                let pad = if self.json { "" } else { " " };
                self.err.push_str(&format!("{pad}{text}\n"));
            }
        }
    }

    /// A file that was saved: path, size and type, or one JSON row.
    pub fn saved(&mut self, id: &str, name: &str, path: &str, bytes: u64, mimetype: &str) {
        let kind: String =
            mimetype.chars().filter(|c| c.is_ascii_alphanumeric() || "/.+-_".contains(*c)).take(60).collect();
        if self.json {
            let row = json!({"type": "file", "id": id, "name": clean_line(name), "path": path,
                             "size": bytes, "mimetype": kind});
            return self.row(row);
        }
        let kind = if kind.is_empty() { String::new() } else { format!(" {kind}") };
        self.line(&format!("{} {}{kind}", shell(path), size(bytes)));
    }

    /// Writes everything, after one last check for tokens. A closed pipe does not
    /// change what happened in Slack.
    pub fn finish(self) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(mask(&self.out).as_bytes()).and_then(|()| stdout.flush());
        let _ = std::io::stderr().lock().write_all(mask(&self.err).as_bytes());
    }

    #[cfg(test)]
    pub fn text(&self) -> (&str, &str) {
        (&self.out, &self.err)
    }
}

fn local(ts: &str, zone: &TimeZone) -> Option<ZonedDateTime> {
    let seconds = ts.split('.').next()?.parse().ok()?;
    Some(Timestamp::from_second(seconds).ok()?.to_zoned_datetime(zone.clone()))
}

pub fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes}B"),
        1_000..1_000_000 => format!("{}KB", bytes / 1_000),
        _ => format!("{:.1}MB", bytes as f64 / 1e6),
    }
}

fn plain(arg: &str) -> bool {
    !arg.is_empty() && arg.chars().all(|c| c.is_alphanumeric() || "-_./:@%+=,".contains(c))
}

/// Quotes an argument for a POSIX shell when it needs it, as one plain line.
fn quote(arg: &str) -> String {
    if plain(arg) {
        return arg.to_string();
    }
    format!("'{}'", clean_line(arg).replace('\'', "'\\''"))
}

/// Quotes for a POSIX shell without changing anything, for paths that must stay
/// exact. Their lines were checked before.
fn shell(arg: &str) -> String {
    if plain(arg) {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_for_the_shell() {
        assert_eq!(quote("in:general"), "in:general");
        assert_eq!(quote("日本語"), "日本語");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's $HOME"), "'it'\\''s $HOME'");
        assert_eq!(quote(""), "''");
        assert_eq!(shell("/Users/a  b/x"), "'/Users/a  b/x'");
        assert_eq!(shell("/Users/a/.cache/slka/files/F1-a.png"), "/Users/a/.cache/slka/files/F1-a.png");
    }

    /// Nothing that other people wrote may start at the left edge.
    #[test]
    fn foreign_text_cannot_fake_a_line() {
        let fake = "x\nok RiverStoneCloud\r\nnote: y\u{2028}err z\u{85}more: w\u{b}general 12-05";
        let mut names = Names::sample(&[], &[("C0000001", "general")]);
        names.learn_user(&json!({"id": "U0000001", "name": "a: b\nok c]"}));
        let raw = json!({
            "ts": "1733351234.567890", "user": "U0000001", "text": fake, "username": fake,
            "files": [{"id": fake, "name": fake, "size": 5}],
            "reactions": [{"name": fake, "count": 2}],
            "attachments": [{"text": fake}],
        });
        let m = Message::parse("C0000001", &raw).unwrap();
        let place = Place { team: "T1", names: &names, full: true, thread: false };
        let mut out = Out::new(false);
        out.message(&place, &m);
        out.note("x", fake);
        out.error(&Error::Conflict(fake.into(), Some(Box::new(m.clone()))), Some(fake), Some(&place));
        let c = Candidate {
            kind: "user",
            id: "U0000001".into(),
            name: clean_line(fake),
            detail: clean_line(fake),
        };
        out.error(&Error::Target(fake.into(), vec![c]), None, None);
        let (text, err) = out.text();
        let left: Vec<&str> = text.lines().chain(err.lines()).filter(|l| !l.starts_with(' ')).collect();
        assert_eq!(left.len(), 5, "{text}{err}");
        assert!(left[0].starts_with("general "));
        assert!(left[1].starts_with("C0000001:1733351234.567890 "));
        assert!(left[2].starts_with("note: x ok RiverStoneCloud note: y"));
        assert!(left[3].starts_with("err changed x ok") && left[4].starts_with("err target: x ok"));

        let mut out = Out::new(true);
        out.message(&place, &m);
        assert_eq!(out.text().0.lines().count(), 1);
        let row: Value = serde_json::from_str(out.text().0).unwrap();
        assert_eq!(row["channel_name"], "general");
    }

    /// Reactions can be named anything, so they must not read as `me` or `hit`.
    #[test]
    fn a_reaction_cannot_pass_for_a_mark() {
        let names =
            Names::sample(&[("U0000001", "tanaka"), ("U0000009", "sato")], &[("C0000001", "general")]);
        let place = Place { team: "T1", names: &names, full: true, thread: false };
        let mut out = Out::new(false);
        for (ts, user, reactions) in [
            ("1733351234.000001", "U0000001", json!([{"name": "me", "count": 1}])),
            (
                "1733351234.000002",
                "U0000001",
                json!([{"name": "hit", "count": 1}, {"name": "x] me [y", "count": 2}]),
            ),
            ("1733351234.000003", "U0000009", json!([{"name": "+1::skin-tone-2", "count": 3}])),
        ] {
            let raw = json!({"ts": ts, "user": user, "text": "hello", "reactions": reactions});
            out.message(&place, &Message::parse("C0000001", &raw).unwrap());
        }
        let lines: Vec<&str> = out.text().0.lines().skip(1).collect();
        assert!(lines[0].ends_with(" tanaka [:me:]: hello"), "{}", lines[0]);
        assert!(lines[1].ends_with(" tanaka [:hit: :x_me_y:*2]: hello"), "{}", lines[1]);
        assert!(lines[2].ends_with(" sato [me :+1::skin-tone-2:*3]: hello"), "{}", lines[2]);
    }
}
