//! A small Slack that behaves like the real one did on 2026-12-05
//! (docs/DESIGN.md chapter 13), including the odd order of `conversations.replies`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};

pub const TEAM: &str = "T0000001";
pub const ME: &str = "U0000001";
pub const GENERAL: &str = "C0000001";
pub const START: u64 = 1_796_400_000;

pub type Params = HashMap<String, String>;

/// What happens to the next call of a method instead of, or before, the answer.
pub enum Fault {
    Status(u16),
    RateLimit(u64),
    Reply(String),
    /// Cut the connection before the request is processed.
    Drop,
    /// Process the request, then cut the connection.
    DropAfter,
    /// Process the request, then send only half of the reply.
    Torn,
    /// Process the request, then send the reply too slowly.
    Slow,
    /// Change something right before the request is processed.
    First(Change),
}

#[derive(Default)]
pub struct State {
    pub messages: Vec<(String, Value)>,
    pub users: Vec<Value>,
    pub channels: Vec<Value>,
    pub calls: Vec<(String, Params)>,
    pub faults: Vec<(String, Fault)>,
    pub scopes: String,
    pub next: u64,
    /// Who the token belongs to. Empty means `ME`.
    pub me: String,
    /// Pages are shorter than asked for, and `has_more` is missing.
    pub short_pages: bool,
    /// `chat.update` answers with text only, as in Slack's documentation.
    pub bare_updates: bool,
    /// Changes that happen right after a reply contained this text.
    pub after: Vec<(String, Change)>,
    /// Answer bad arguments like Slack does. Otherwise they are a bug in `slka`.
    pub lenient: bool,
    /// `http://127.0.0.1:PORT` of this server.
    pub origin: String,
    /// What `files.info` knows.
    pub files: Vec<Value>,
    /// What a GET of a path answers.
    pub routes: Vec<(String, Route)>,
    /// Every GET that arrived: path, and headers with lower-case names.
    pub gets: Vec<(String, Vec<(String, String)>)>,
}

/// The answer to a GET.
#[derive(Clone)]
pub struct Route {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Send only this many bytes of the body, then close the connection.
    pub cut: Option<usize>,
    /// Wait this long before answering.
    pub wait: Option<Duration>,
    /// Wait this long after the cut part, before closing.
    pub hang: Option<Duration>,
}

impl Route {
    pub fn status(status: u16) -> Route {
        Route { status, headers: Vec::new(), body: b"no".to_vec(), cut: None, wait: None, hang: None }
    }

    pub fn file(kind: &str, body: &[u8]) -> Route {
        let headers = vec![("Content-Type".into(), kind.into())];
        Route { headers, body: body.to_vec(), ..Route::status(200) }
    }

    pub fn redirect(status: u16, location: &str) -> Route {
        let headers = vec![("Location".into(), location.into())];
        Route { headers, body: b"moved".to_vec(), ..Route::status(status) }
    }
}

pub type Change = Box<dyn FnOnce(&mut State) + Send>;

pub fn ts(n: u64) -> String {
    format!("{}.{:06}", START + n, 100)
}

pub fn user(id: &str, name: &str) -> Value {
    json!({"id": id, "name": format!("login-{}", id.to_lowercase()), "deleted": false,
           "profile": {"display_name": name, "real_name": format!("{name} full")}})
}

/// Plain text with mentions. Other Markdown stays as it is.
pub fn rich(text: &str) -> Value {
    let mut elements = Vec::new();
    for (i, part) in text.split("<@").enumerate() {
        let (user, rest) = match part.split_once('>') {
            Some((id, rest)) if i > 0 && id.starts_with('U') => (Some(id), rest.to_string()),
            _ => (None, format!("{}{part}", if i > 0 { "<@" } else { "" })),
        };
        elements.extend(user.map(|id| json!({"type": "user", "user_id": id})));
        if !rest.is_empty() {
            elements.push(json!({"type": "text", "text": rest}));
        }
    }
    json!([{"type": "rich_text", "block_id": "b1", "elements": [
        {"type": "rich_text_section", "elements": elements}]}])
}

impl State {
    pub fn add(&mut self, channel: &str, n: u64, user: &str, text: &str) -> String {
        let message =
            json!({"type": "message", "user": user, "ts": ts(n), "text": text, "blocks": rich(text)});
        self.messages.push((channel.to_string(), message));
        ts(n)
    }

    pub fn reply(&mut self, channel: &str, root: u64, n: u64, user: &str, text: &str) -> String {
        let at = self.add(channel, n, user, text);
        self.get(channel, &at).unwrap()["thread_ts"] = ts(root).into();
        let parent = self.get(channel, &ts(root)).unwrap();
        parent["thread_ts"] = ts(root).into();
        parent["reply_count"] = (parent["reply_count"].as_u64().unwrap_or(0) + 1).into();
        at
    }

    pub fn get(&mut self, channel: &str, ts: &str) -> Option<&mut Value> {
        self.messages.iter_mut().find(|(c, m)| c == channel && m["ts"] == ts).map(|(_, m)| m)
    }

    pub fn set_text(&mut self, channel: &str, ts: &str, text: &str) {
        let message = self.get(channel, ts).unwrap();
        message["text"] = text.into();
        message["blocks"] = rich(text);
    }

    /// A file that `files.info` knows, served at its download address. Returns
    /// the path of that address.
    pub fn add_file(&mut self, id: &str, name: &str, kind: &str, body: &[u8]) -> String {
        let path = format!("/files-pri/{TEAM}-{id}/download");
        let url = format!("{}{path}", self.origin);
        self.files.push(json!({"id": id, "name": name, "title": name, "mimetype": kind, "size": body.len(),
            "mode": "hosted", "is_external": false, "file_access": "visible",
            "url_private": url, "url_private_download": url}));
        self.routes.push((path.clone(), Route::file(kind, body)));
        path
    }

    pub fn file(&mut self, id: &str) -> &mut Value {
        self.files.iter_mut().find(|f| f["id"] == id).unwrap()
    }

    pub fn route(&mut self, path: &str, route: Route) {
        self.routes.retain(|(p, _)| p != path);
        self.routes.push((path.to_string(), route));
    }

    pub fn count(&self, method: &str) -> usize {
        self.calls.iter().filter(|(m, _)| m == method).count()
    }

    pub fn texts(&self, channel: &str) -> Vec<String> {
        let of = self.messages.iter().filter(|(c, _)| c == channel);
        of.map(|(_, m)| m["text"].as_str().unwrap().to_string()).collect()
    }

    fn history(&self, p: &Params) -> Value {
        let channel = p.get("channel").map_or("", String::as_str);
        if !self.known(channel) {
            return error("channel_not_found");
        }
        let all = self.messages.iter().filter(|(c, m)| {
            c == channel && (m["thread_ts"].is_null() || m["thread_ts"] == m["ts"]) && inside(m, p)
        });
        let mut found: Vec<Value> = all.map(|(_, m)| m.clone()).collect();
        found.sort_by_key(|m| m["ts"].as_str().unwrap().to_string());
        let mut limit: usize = p.get("limit").map_or(100, |l| l.parse().unwrap());
        let skip: usize = p.get("cursor").map_or(0, |c| c.parse().unwrap());
        // `oldest` alone returns the oldest part.
        if p.contains_key("oldest") && !p.contains_key("latest") {
            let more = found.len() > limit;
            found.truncate(limit);
            found.reverse();
            return json!({"ok": true, "messages": found, "has_more": more});
        }
        found.reverse();
        if self.short_pages {
            // The first page is empty, the others are half full.
            limit = if skip == 0 { 0 } else { limit.div_ceil(2) };
        }
        let next = if self.short_pages && skip == 0 { 1 } else { skip + limit };
        let from = if self.short_pages { skip.saturating_sub(1) } else { skip };
        let more = !found.is_empty() && next - usize::from(self.short_pages) < found.len();
        let page: Vec<Value> = found.into_iter().skip(from).take(limit).collect();
        let cursor = if more { next.to_string() } else { String::new() };
        let mut reply = json!({"ok": true, "messages": page, "response_metadata": {"next_cursor": cursor}});
        if !self.short_pages {
            reply["has_more"] = more.into();
        }
        reply
    }

    fn replies(&self, p: &Params) -> Value {
        let (channel, root) = (&p["channel"], &p["ts"]);
        let all = || self.messages.iter().filter(|(c, _)| c == channel).map(|(_, m)| m);
        let Some(target) = all().find(|m| m["ts"] == root.as_str()) else {
            return error("thread_not_found");
        };
        // A reply's own timestamp returns only that reply.
        if !target["thread_ts"].is_null() && target["thread_ts"] != target["ts"] {
            return json!({"ok": true, "messages": [target], "has_more": false});
        }
        let replies =
            all().filter(|m| m["thread_ts"] == root.as_str() && m["ts"] != root.as_str() && inside(m, p));
        let mut found: Vec<Value> = replies.cloned().collect();
        found.sort_by_key(|m| m["ts"].as_str().unwrap().to_string());
        let limit: usize = p.get("limit").map_or(100, |l| l.parse().unwrap());
        let skip: usize = p.get("cursor").map_or(0, |c| c.parse().unwrap());
        let total = found.len();
        // Without `oldest` the newest page comes first, with it the oldest.
        let page: Vec<Value> = if p.contains_key("oldest") {
            found.into_iter().skip(skip).take(limit).collect()
        } else {
            let end = total.saturating_sub(skip);
            found[end.saturating_sub(limit)..end].to_vec()
        };
        let next = if skip + limit < total { (skip + limit).to_string() } else { String::new() };
        let mut messages = vec![target.clone()];
        messages.extend(page);
        let more = !next.is_empty() && !self.short_pages;
        json!({"ok": true, "messages": messages, "has_more": more, "response_metadata": {"next_cursor": next}})
    }

    /// Every word must match. Dates and other operators are accepted but ignored.
    fn matches(&self, word: &str, channel: &str, m: &Value) -> bool {
        let bare = |s: &str| s.trim_matches(['<', '>', '@', '#', '"']).to_lowercase();
        let named = |item: &Value, name: &str| {
            [&item["id"], &item["name"], &item["profile"]["display_name"]]
                .iter()
                .any(|v| v.as_str().is_some_and(|v| v.to_lowercase() == name))
        };
        match word.trim_matches('"').split_once(':') {
            Some(("in", name)) => self.channels.iter().any(|c| c["id"] == channel && named(c, &bare(name))),
            Some(("from", "me")) => m["user"] == ME,
            Some(("mentions", "me")) => m["text"].as_str().unwrap().contains(&format!("<@{ME}>")),
            Some(("from", name)) => self.users.iter().any(|u| u["id"] == m["user"] && named(u, &bare(name))),
            Some(("after" | "before" | "on" | "during" | "has" | "is", _)) => true,
            _ => m["text"].as_str().unwrap().to_lowercase().contains(&word.trim_matches('"').to_lowercase()),
        }
    }

    fn search(&self, p: &Params) -> Value {
        let words: Vec<&str> = p["query"].split_whitespace().collect();
        let all = self.messages.iter().filter(|(c, m)| words.iter().all(|w| self.matches(w, c, m)));
        let mut found: Vec<Value> = all
            .map(|(channel, m)| {
                let mut hit = m.clone();
                let id = hit["ts"].as_str().unwrap().replace('.', "");
                let mut link = format!("https://acme.slack.com/archives/{channel}/p{id}");
                if let Some(root) = hit["thread_ts"].as_str().filter(|t| *t != hit["ts"]) {
                    link.push_str(&format!("?thread_ts={root}"));
                }
                hit.as_object_mut().unwrap().remove("thread_ts");
                hit["permalink"] = link.into();
                hit["text"] = format!("search changes this {}", hit["text"]).into();
                hit["blocks"][0]["block_id"] = "other".into();
                hit["channel"] = self.channels.iter().find(|c| c["id"] == channel.as_str()).unwrap().clone();
                hit
            })
            .collect();
        found.sort_by_key(|m| m["ts"].as_str().unwrap().to_string());
        found.reverse();
        let number = |key: &str, or: usize| p.get(key).map_or(or, |n| n.parse().unwrap());
        let (count, page) = (number("count", 20), number("page", 1));
        let pages = found.len().div_ceil(count);
        let found: Vec<Value> = found.into_iter().skip((page - 1) * count).take(count).collect();
        json!({"ok": true, "messages": {"matches": found, "paging": {"pages": pages}}})
    }

    fn known(&self, channel: &str) -> bool {
        self.channels.iter().any(|c| c["id"] == channel)
    }

    fn write(&mut self, method: &str, p: &Params) -> Value {
        let mut channel = p["channel"].clone();
        // Slack also accepts a person or a channel name here.
        if self.lenient && method == "chat.postMessage" {
            let name = channel.trim_start_matches('#');
            if self.users.iter().any(|u| u["id"] == name) {
                let open = self.answer("conversations.open", &Params::from([("users".into(), name.into())]));
                channel = open["channel"]["id"].as_str().unwrap().to_string();
            } else if let Some(found) = self.channels.iter().find(|c| c["name"] == name) {
                channel = found["id"].as_str().unwrap().to_string();
            }
        }
        if !self.known(&channel) {
            return error("channel_not_found");
        }
        let content = |p: &Params| match (p.get("markdown_text"), p.get("blocks")) {
            (Some(text), None) => (text.clone(), rich(text)),
            (None, Some(blocks)) => {
                (p.get("text").cloned().unwrap_or_default(), serde_json::from_str(blocks).unwrap())
            }
            (None, None) if p.contains_key("text") => (p["text"].clone(), rich(&p["text"])),
            other => panic!("unexpected content {other:?}"),
        };
        match method {
            "chat.postMessage" => {
                let (text, blocks) = content(p);
                if text.chars().count() > 12_000 {
                    return error("msg_too_long");
                }
                self.next += 1;
                let n = 100_000 + self.next;
                let at = match p.get("thread_ts") {
                    Some(root) => {
                        let root: u64 = root.split('.').next().unwrap().parse().unwrap();
                        self.reply(&channel, root - START, n, ME, &text)
                    }
                    None => self.add(&channel, n, ME, &text),
                };
                let message = self.get(&channel, &at).unwrap();
                message["blocks"] = blocks;
                json!({"ok": true, "channel": channel, "ts": at, "message": message})
            }
            "chat.update" => {
                let (text, blocks) = content(p);
                let Some(message) = self.get(&channel, &p["ts"]) else { return error("message_not_found") };
                if message["user"] != ME {
                    return error("cant_update_message");
                }
                message["text"] = text.clone().into();
                message["blocks"] = blocks.clone();
                if self.bare_updates {
                    return json!({"ok": true, "channel": channel, "ts": p["ts"], "text": text,
                                  "message": {"user": ME, "text": text}});
                }
                // The reply leaves out files, as Slack may do.
                json!({"ok": true, "channel": channel, "ts": p["ts"],
                       "message": {"user": ME, "text": text, "blocks": blocks}})
            }
            "chat.delete" => {
                if self.get(&channel, &p["ts"]).is_some_and(|m| m["user"] != ME) {
                    return error("cant_delete_message");
                }
                let before = self.messages.len();
                self.messages.retain(|(c, m)| *c != channel || m["ts"] != p["ts"].as_str());
                if self.messages.len() == before { error("message_not_found") } else { json!({"ok": true}) }
            }
            _ => {
                let Some(message) = self.get(&channel, &p["timestamp"]) else {
                    return error("message_not_found");
                };
                if method == "reactions.add" {
                    message["reactions"] = json!([{"name": p["name"], "count": 1, "users": [ME]}]);
                } else {
                    message["reactions"] = json!([]);
                }
                json!({"ok": true})
            }
        }
    }

    fn answer(&mut self, method: &str, p: &Params) -> Value {
        match method {
            "auth.test" => json!({"ok": true, "url": "https://acme.slack.com/", "team": "Acme Inc",
                                  "user": "sato", "team_id": TEAM, "user_id": ME}),
            "users.list" => json!({"ok": true, "members": self.users}),
            "users.info" => match self.users.iter().find(|u| u["id"] == p["user"].as_str()) {
                Some(user) => json!({"ok": true, "user": user}),
                None => error("user_not_found"),
            },
            "users.conversations" | "conversations.list" => {
                let open: Vec<&Value> = self.channels.iter().filter(|c| c["is_im"] != true).collect();
                json!({"ok": true, "channels": open})
            }
            "conversations.info" => match self.channels.iter().find(|c| c["id"] == p["channel"].as_str()) {
                Some(channel) => json!({"ok": true, "channel": channel}),
                None => error("channel_not_found"),
            },
            "conversations.open" => {
                // A DM belongs to two people, so it depends on who asks.
                let own = self.me.is_empty() || self.me == ME;
                let id = p["users"].replace('U', if own { "D" } else { "D9" });
                if !self.known(&id) {
                    self.channels.push(json!({"id": id, "is_im": true, "user": p["users"]}));
                }
                json!({"ok": true, "channel": {"id": id}})
            }
            "conversations.history" => self.history(p),
            "conversations.replies" => self.replies(p),
            "files.info" => match self.files.iter().find(|f| f["id"] == p["file"].as_str()) {
                Some(file) => json!({"ok": true, "file": file}),
                None => error("file_not_found"),
            },
            "search.messages" => self.search(p),
            "chat.getPermalink" => {
                let id = p["message_ts"].replace('.', "");
                json!({"ok": true, "permalink": format!("https://acme.slack.com/archives/{}/p{id}", p["channel"])})
            }
            m if m.starts_with("chat.") || m.starts_with("reactions.") => self.write(method, p),
            "test.numbers" => json!({"ok": true}),
            _ => error("unknown_method"),
        }
    }
}

fn error(name: &str) -> Value {
    json!({"ok": false, "error": name})
}

fn inside(m: &Value, p: &Params) -> bool {
    let at = m["ts"].as_str().unwrap();
    p.get("oldest").is_none_or(|t| at > t.as_str()) && p.get("latest").is_none_or(|t| at < t.as_str())
}

fn decode(text: &str) -> String {
    let (mut out, mut bytes) = (Vec::new(), text.bytes());
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next().unwrap(), bytes.next().unwrap()];
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap());
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).unwrap()
}

pub struct Slack {
    pub state: Arc<Mutex<State>>,
    pub url: String,
    pub home: PathBuf,
}

impl Slack {
    /// A server, and a home directory with a token for it.
    pub fn start() -> Slack {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!("slka-cli-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let server = Server::start();
        {
            let mut state = server.state.lock().unwrap();
            state.users = vec![user(ME, "sato"), user("U0000002", "tanaka"), user("U0000003", "鈴木 花子")];
            state.channels = vec![
                json!({"id": GENERAL, "name": "general", "is_channel": true}),
                json!({"id": "C0000002", "name": "random", "is_channel": true}),
            ];
        }
        let url = format!("{}/api/", server.origin);
        let slack = Slack { state: server.state, url, home };
        let done = slack.run_with(&["auth"], Some(&token()));
        assert!(done.status.success(), "{done:?}");
        slack.state().calls.clear();
        slack
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn fault(&self, method: &str, fault: Fault) {
        self.state().faults.push((method.to_string(), fault));
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slka"));
        command.env_clear().env("HOME", &self.home).env("SLKA_TEST_URL", &self.url).env("TZ", "Asia/Tokyo");
        command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    pub fn run_with(&self, args: &[&str], input: Option<&str>) -> Output {
        let mut command = self.command(args);
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        }
        child.wait_with_output().unwrap()
    }

    /// Exit code, standard output and standard error.
    pub fn run(&self, args: &[&str]) -> (i32, String, String) {
        let done = self.run_with(args, None);
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        (done.status.code().unwrap_or(-1), text(done.stdout), text(done.stderr))
    }

    /// Standard output of a command that must succeed.
    pub fn ok(&self, args: &[&str]) -> String {
        let (code, out, err) = self.run(args);
        assert_eq!((code, err.as_str()), (0, ""), "{args:?}\n{out}");
        out
    }

    /// The handle of the message that shows this text.
    pub fn handle(&self, args: &[&str], text: &str) -> String {
        let out = self.ok(args);
        let line = out.lines().find(|l| l.contains(text)).unwrap_or_else(|| panic!("{text} not in {out}"));
        line.split(' ').next().unwrap().to_string()
    }

    /// Every file except `tokens`, for leak checks.
    pub fn saved(&self) -> String {
        let files = std::fs::read_dir(self.home.join(".config/slka")).unwrap();
        let files = files.map(|f| f.unwrap()).filter(|f| f.file_name() != "tokens");
        files.map(|f| std::fs::read_to_string(f.path()).unwrap()).collect()
    }
}

/// A server on its own port. Another one stands for a host that is not Slack.
pub struct Server {
    pub state: Arc<Mutex<State>>,
    pub origin: String,
}

impl Server {
    pub fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State { origin: origin.clone(), ..State::default() }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&shared);
                std::thread::spawn(move || drop(serve(stream, &state)));
            }
        });
        Server { state, origin }
    }

    pub fn gets(&self) -> Vec<(String, Vec<(String, String)>)> {
        self.state.lock().unwrap().gets.clone()
    }
}

impl Drop for Slack {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Built at run time so that the secret scanner never sees a token here.
pub fn token() -> String {
    format!("xox{}-{}", "p", "1-2-3-abcdef0123456789")
}

pub fn words(handle: &str) -> usize {
    let distinct: HashSet<char> = handle.chars().filter(|c| !c.is_ascii_alphabetic()).collect();
    if distinct.is_empty() { handle.chars().filter(char::is_ascii_uppercase).count() } else { 0 }
}

/// Answers requests on one connection until it closes.
fn serve(stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut words = line.split(' ');
        let (verb, path) = (words.next().unwrap().to_string(), words.next().unwrap().to_string());
        let mut headers = Vec::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let Some((name, value)) = header.trim().split_once(": ") else { break };
            headers.push((name.to_lowercase(), value.to_string()));
        }
        if verb == "GET" {
            if get(&mut stream, state, path, headers)? {
                continue;
            }
            return Ok(());
        }
        let method = path.trim_start_matches("/api/").to_string();
        let header = |name: &str| headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
        let length = header("content-length").map_or(0, |v| v.parse().unwrap());
        let authorized = header("authorization") == Some(format!("Bearer {}", token()));
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let body = String::from_utf8(body).unwrap();
        assert!(authorized, "wrong token");
        let pairs = body.split('&').filter_map(|p| p.split_once('='));
        let mut params: Params = pairs.map(|(k, v)| (decode(k), decode(v))).collect();
        if body.starts_with('{') {
            let json: HashMap<String, Value> = serde_json::from_str(&body).unwrap_or_default();
            let text = |v: Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
            params = json.into_iter().map(|(k, v)| (k, text(v))).collect();
            params.insert("json".to_string(), body.clone());
        }
        let fault = {
            let mut s = state.lock().unwrap();
            s.calls.push((method.clone(), params.clone()));
            let at = s.faults.iter().position(|(m, _)| *m == method);
            at.map(|i| s.faults.remove(i).1)
        };
        let send = |stream: &mut TcpStream, status: u16, extra: &str, body: &str, part: usize| {
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes())?;
            stream.write_all(&body.as_bytes()[..part])?;
            stream.flush()
        };
        match fault {
            Some(Fault::Status(status)) => {
                send(&mut stream, status, "", "oops", 4)?;
                continue;
            }
            Some(Fault::RateLimit(seconds)) => {
                send(&mut stream, 429, &format!("Retry-After: {seconds}\r\n"), "{}", 2)?;
                continue;
            }
            Some(Fault::Reply(text)) => {
                send(&mut stream, 200, "", &text, text.len())?;
                continue;
            }
            Some(Fault::Drop) => return Ok(()),
            Some(Fault::First(change)) => change(&mut state.lock().unwrap()),
            Some(Fault::DropAfter) => {
                state.lock().unwrap().answer(&method, &params);
                return Ok(());
            }
            Some(Fault::Torn) => {
                let text = state.lock().unwrap().answer(&method, &params).to_string();
                return send(&mut stream, 200, "", &text, text.len() / 2);
            }
            Some(Fault::Slow) => {
                let text = state.lock().unwrap().answer(&method, &params).to_string();
                send(&mut stream, 200, "", &text, text.len() / 2)?;
                std::thread::sleep(Duration::from_secs(25));
                return Ok(());
            }
            None => {}
        }
        let (reply, scopes) = {
            let mut s = state.lock().unwrap();
            let reply = if s.lenient {
                let answer = catch_unwind(AssertUnwindSafe(|| s.answer(&method, &params)));
                answer.unwrap_or_else(|_| error("invalid_arguments")).to_string()
            } else {
                s.answer(&method, &params).to_string()
            };
            if let Some(i) = s.after.iter().position(|(text, _)| reply.contains(text.as_str())) {
                s.after.remove(i).1(&mut s);
            }
            (reply, s.scopes.clone())
        };
        let extra = if scopes.is_empty() { String::new() } else { format!("X-OAuth-Scopes: {scopes}\r\n") };
        send(&mut stream, 200, &extra, &reply, reply.len())?;
    }
}

/// Answers a GET from the routes, and records it. False when the connection was
/// closed on purpose.
fn get(
    stream: &mut TcpStream,
    state: &Mutex<State>,
    path: String,
    headers: Vec<(String, String)>,
) -> std::io::Result<bool> {
    let route = {
        let mut s = state.lock().unwrap();
        s.gets.push((path.clone(), headers));
        s.routes.iter().find(|(p, _)| *p == path).map(|(_, r)| r.clone())
    };
    let route = route.unwrap_or(Route::status(404));
    if let Some(wait) = route.wait {
        std::thread::sleep(wait);
    }
    let mut head = format!("HTTP/1.1 {} X\r\nContent-Length: {}\r\n", route.status, route.body.len());
    for (name, value) in &route.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&route.body[..route.cut.unwrap_or(route.body.len())])?;
    stream.flush()?;
    if let Some(hang) = route.hang {
        std::thread::sleep(hang);
    }
    Ok(route.cut.is_none())
}
