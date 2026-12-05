//! What each command does (docs/DESIGN.md 5.3 and chapter 8).

use std::collections::HashSet;
use std::io::{IsTerminal, Read};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use serde_json::Value;

use crate::args::{Change, Command, Global, Text};
use crate::download;
use crate::error::{Error, Result};
use crate::handles::Record;
use crate::help;
use crate::mentions::{self, Piece};
use crate::names;
use crate::out::{Out, Place};
use crate::render::{self, Message};
use crate::session::{Aim, App, Found, Session, parallel};
use crate::slack::{self, Body, Client, Kind};
use crate::store::Store;
use crate::target::{self, Spec};
use crate::token::{self, SecretToken, Workspace, mask_json};

const HISTORY_PAGES: usize = 5;
const THREAD_PAGES: usize = 10;
const THREAD_PAGES_AROUND: usize = 3;
const CONTEXT_HITS: usize = 5;
const FIND_LIMIT: usize = 20;

pub fn run(global: &Global, command: Command, out: &mut Out) -> u8 {
    match dispatch(global, command, out) {
        Ok(code) => code,
        Err(error) => {
            out.error(&error, None, None);
            error.exit()
        }
    }
}

fn home() -> Result<std::path::PathBuf> {
    std::env::home_dir()
        .filter(|h| h.is_absolute())
        .ok_or_else(|| Error::Local("the home directory is unknown".into()))
}

fn dispatch(global: &Global, command: Command, out: &mut Out) -> Result<u8> {
    match command {
        Command::Help(None) => {
            out.line(help::ALL.trim_end());
            return Ok(0);
        }
        Command::Help(Some(name)) => {
            let text =
                help::about(&name).ok_or_else(|| Error::Usage("no such command. Run: slka help".into()))?;
            out.line(text.trim_end());
            return Ok(0);
        }
        Command::Version => {
            out.line(concat!("slka ", env!("CARGO_PKG_VERSION")));
            return Ok(0);
        }
        Command::Auth { check, remove, open } => return auth(global, check, remove, open, out),
        _ => {}
    }
    // Read standard input first, so that a slow pipe does not use up the deadline.
    let command = with_stdin(command)?;
    let none = || Error::Auth("no token yet. Run: slka auth".into());
    let home = home()?;
    let store = Store::open(&home, false)?.ok_or_else(none)?;
    let workspaces = token::load(&store)?;
    token::choose(&workspaces, global.workspace.as_deref())?;
    let client = Client::new();
    let app =
        App { client: &client, store: &store, workspaces: &workspaces, wanted: global.workspace.as_deref() };
    match command {
        Command::Read { targets, n, before, after, full } => {
            let before = bound(&app, before, out)?;
            let after = bound(&app, after, out)?;
            let range = Range { n, before, after, full };
            each(&targets, out, |target, out| read(&app, target, &range, out))
        }
        Command::Search { query, n, page, context } => search(&app, &query, n, page, context, out),
        Command::Post { target, text: Text::Literal(text) } => post(&app, &target, &text, out),
        Command::Edit { target, change } => edit(&app, &target, change, out),
        Command::Delete { targets } => each(&targets, out, |target, out| delete(&app, target, out)),
        Command::React { target, emoji, remove } => react(&app, &target, &emoji, remove, out),
        Command::Download { targets, dir, max } => {
            download::run(&app, &home, &targets, dir.as_deref(), max, out)
        }
        Command::Find { text } => find(&app, &text, out),
        Command::Api { method, params, body } => api(&app, &method, &params, body, out),
        _ => Err(Error::Usage("run: slka help".into())),
    }
}

/// Runs one step per target. One failure does not stop the others.
fn each(
    targets: &[String],
    out: &mut Out,
    mut step: impl FnMut(&str, &mut Out) -> std::result::Result<(), Failed>,
) -> Result<u8> {
    let mut codes = Vec::new();
    for target in targets {
        out.new_group();
        codes.push(match step(target, out) {
            Ok(()) => 0,
            Err(Failed::Shown(code)) => code,
            Err(Failed::Error(error)) => {
                let target = (targets.len() > 1).then_some(target.as_str());
                out.error(&error, target, None);
                error.exit()
            }
        });
    }
    let first = codes.first().copied().unwrap_or(0);
    let same = codes.iter().all(|c| *c == first);
    Ok(if same { first } else { 3 })
}

enum Failed {
    /// The error was printed already.
    Shown(u8),
    Error(Error),
}

impl From<Error> for Failed {
    fn from(error: Error) -> Failed {
        Failed::Error(error)
    }
}

fn with_stdin(mut command: Command) -> Result<Command> {
    let slot = match &mut command {
        Command::Post { text, .. } | Command::Edit { change: Change::All(text), .. } => Some(text),
        Command::Api { body: Some(text), .. } => Some(text),
        _ => None,
    };
    if let Some(slot) = slot
        && *slot == Text::Stdin
    {
        let mut text = String::new();
        let read = std::io::stdin().lock().read_to_string(&mut text);
        read.map_err(|e| Error::Usage(format!("standard input: {e}")))?;
        let text = text.trim_end_matches(['\n', '\r']).to_string();
        if text.trim().is_empty() {
            return Err(Error::Usage("standard input is empty".into()));
        }
        *slot = Text::Literal(text);
    }
    Ok(command)
}

fn literal(text: Text) -> String {
    match text {
        Text::Literal(text) => text,
        Text::Stdin => String::new(),
    }
}

// ------------------------------------------------------------------- read

struct Range {
    n: usize,
    before: Option<Bound>,
    after: Option<Bound>,
    full: bool,
}

/// A time or a message: how to write it again later, and as a Slack timestamp.
struct Bound {
    text: String,
    ts: String,
}

fn bound(app: &App, text: Option<String>, out: &Out) -> Result<Option<Bound>> {
    let Some(text) = text else { return Ok(None) };
    if let Some(ts) = target::parse_time(&text, Timestamp::now(), out.zone())? {
        // `2h` would mean another time when the next page is read.
        let relative = text.ends_with(|c: char| c.is_ascii_alphabetic());
        return Ok(Some(Bound { text: if relative { ts.clone() } else { text }, ts }));
    }
    let (_, spec, record) = app.open(&text)?;
    match (spec, record) {
        (Spec::Message { ts, .. }, _) | (_, Some(Record { ts, .. })) => Ok(Some(Bound { text, ts })),
        _ => Err(Error::Usage("use a message, 2h, 3d or 2026-12-01 here".into())),
    }
}

/// A list that must be in the reply. A missing one is not an empty one.
fn items<'a>(reply: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    reply[key].as_array().ok_or_else(|| Error::Network(format!("Slack's reply has no {key}")))
}

fn messages(channel: &str, reply: &Value) -> Result<Vec<Message>> {
    items(reply, "messages")?.iter().map(|m| Message::parse(channel, m)).collect()
}

/// Slack timestamps have the same number of digits until the year 2286.
fn sort(messages: &mut Vec<Message>) {
    messages.sort_by(|a, b| a.ts.cmp(&b.ts));
    messages.dedup_by(|a, b| a.ts == b.ts);
}

/// The newest `n` messages between two times, and whether older ones remain.
/// One call is enough unless Slack returns a page that is not full.
fn history(
    s: &Session,
    channel: &str,
    n: usize,
    after: Option<&str>,
    before: Option<&str>,
) -> Result<(Vec<Message>, bool)> {
    let limit = n.to_string();
    let mut params = vec![("channel", channel), ("limit", &limit), ("inclusive", "false")];
    // With only `oldest`, Slack returns the oldest messages instead of the newest.
    let soon = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() + 3600;
    let soon = format!("{soon}.000000");
    params.extend(after.map(|t| ("oldest", t)));
    params.extend(before.or(after.map(|_| soon.as_str())).map(|t| ("latest", t)));
    let mut found = Vec::new();
    let mut page = Page::default();
    for _ in 0..HISTORY_PAGES {
        let reply = s.call(Kind::Read, "conversations.history", &page.add_to(&params))?;
        found.extend(messages(channel, &reply)?);
        page = Page::after(&reply);
        if page.cursor.is_empty() || found.len() >= n {
            break;
        }
    }
    sort(&mut found);
    let extra = found.len().saturating_sub(n);
    found.drain(..extra);
    Ok((found, extra > 0 || page.more))
}

/// Where the next page starts. Either sign alone means that there is more.
#[derive(Default)]
struct Page {
    cursor: String,
    more: bool,
}

impl Page {
    fn after(reply: &Value) -> Page {
        let cursor = reply["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
        Page { more: reply["has_more"] == true || !cursor.is_empty(), cursor }
    }

    fn add_to<'a>(&'a self, params: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        let mut params = params.to_vec();
        if !self.cursor.is_empty() {
            params.push(("cursor", &self.cursor));
        }
        params
    }
}

/// A whole thread between two times. The order in which Slack returns pages is
/// not reliable, so everything is read and then sorted. Returns false when the
/// thread has more pages than allowed.
fn thread(
    s: &Session,
    channel: &str,
    root: &str,
    after: Option<&str>,
    before: Option<&str>,
    pages: usize,
) -> Result<(Vec<Message>, bool)> {
    let mut params = vec![("channel", channel), ("ts", root), ("limit", "200")];
    params.extend(after.map(|t| ("oldest", t)));
    params.extend(before.map(|t| ("latest", t)));
    let mut found = Vec::new();
    let mut page = Page::default();
    for _ in 0..pages {
        let reply = s.call(Kind::Read, "conversations.replies", &page.add_to(&params))?;
        found.extend(messages(channel, &reply)?);
        page = Page::after(&reply);
        if page.cursor.is_empty() {
            break;
        }
    }
    sort(&mut found);
    Ok((found, !page.more))
}

fn show(s: &mut Session, mut found: Vec<Message>, full: bool, thread: bool, out: &mut Out) -> Vec<Message> {
    s.prepare(&mut found, full, out);
    let place = s.place(full, thread);
    for m in &found {
        out.message(&place, m);
    }
    found
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

fn read(app: &App, target: &str, range: &Range, out: &mut Out) -> std::result::Result<(), Failed> {
    let (mut s, spec, record) = app.open(target)?;
    let ts = |bound: &'_ Option<Bound>| bound.as_ref().map(|b| b.ts.clone());
    let (after, before) = (ts(&range.after), ts(&range.before));
    let (after, before) = (after.as_deref(), before.as_deref());
    let mut more = strings(&["read", target]);
    match s.find(spec, record, false)? {
        Found::Channel(channel) => {
            let (found, rest) = history(&s, &channel, range.n, after, before)?;
            let found = show(&mut s, found, range.full, false, out);
            if found.is_empty() {
                let text =
                    if rest { "nothing was found yet; try an earlier --before" } else { "no messages" };
                out.note("empty", text);
            }
            if let Some(first) = found.first().filter(|_| rest) {
                more.extend(strings(&["--before", &first.id()]));
                if let Some(after) = &range.after {
                    more.extend(strings(&["--after", &after.text]));
                }
                page_size(&mut more, range);
                out.more(&app.with_workspace(more));
            }
        }
        Found::Message(aim) if range.n == 1 => {
            let found = vec![s.fetch(&aim.channel, &aim.ts)?];
            show(&mut s, found, range.full, false, out);
        }
        Found::Message(aim) => read_thread(app, &mut s, &aim, range, (after, before), more, out)?,
    }
    Ok(())
}

fn page_size(more: &mut Vec<String>, range: &Range) {
    if range.n != 20 {
        more.extend(strings(&["-n", &range.n.to_string()]));
    }
    if range.full {
        more.push("--full".into());
    }
}

fn read_thread(
    app: &App,
    s: &mut Session,
    aim: &Aim,
    range: &Range,
    (after, before): (Option<&str>, Option<&str>),
    mut more: Vec<String>,
    out: &mut Out,
) -> Result<()> {
    let root = s.root(aim)?;
    let ranged = after.is_some() || before.is_some();
    let (all, complete) = thread(s, &aim.channel, &root, after, before, THREAD_PAGES)?;
    let span = (all.first().map(|m| m.ts.clone()), all.last().map(|m| m.ts.clone()));
    let (mut parent, mut replies): (Vec<_>, Vec<_>) = all.into_iter().partition(|m| m.ts == root);
    // Slack may include messages at the bounds.
    replies.retain(|m| after.is_none_or(|t| m.ts.as_str() > t) && before.is_none_or(|t| m.ts.as_str() < t));
    let from_reply = aim.ts != root && !ranged;
    let mut rest = false;
    if from_reply {
        // Read on from this reply.
        replies.retain(|m| m.ts >= aim.ts);
        rest = replies.len() > range.n;
        replies.truncate(range.n);
    } else if replies.len() > range.n {
        rest = true;
        replies.drain(..replies.len() - range.n);
    }
    // Continued pages do not repeat the parent.
    if ranged {
        parent.clear();
    }
    let shown_parent = parent.len();
    parent.extend(replies);
    let found = show(s, parent, range.full, true, out);
    if found.is_empty() {
        out.note("empty", "no replies in this range");
    }
    if let (Some(first), Some(last)) = (found.get(shown_parent), found.last())
        && rest
    {
        if from_reply {
            more = strings(&["read", &last.id()]);
        } else {
            more.extend(strings(&["--before", &first.id()]));
            if let Some(after) = &range.after {
                more.extend(strings(&["--after", &after.text]));
            }
        }
        page_size(&mut more, range);
        out.more(&app.with_workspace(more));
    }
    if !complete {
        let (from, to) = (span.0.unwrap_or_default(), span.1.unwrap_or_default());
        out.note(
            "partial",
            &format!(
                "this thread is very long; only part of it, between {from} and {to}, was read. \
             Read other parts with --after and --before"
            ),
        );
    }
    Ok(())
}

// ----------------------------------------------------------------- search

struct Group {
    thread: Option<String>,
    messages: Vec<Message>,
}

fn search(app: &App, query: &str, n: usize, page: usize, context: usize, out: &mut Out) -> Result<u8> {
    let ws = token::choose(app.workspaces, app.wanted)?;
    let mut s = app.session(ws)?;
    let (count, number) = (n.to_string(), page.to_string());
    let params =
        [("query", query), ("count", &count), ("page", &number), ("sort", "timestamp"), ("sort_dir", "desc")];
    let reply = s.call(Kind::Read, "search.messages", &params)?;
    let found = &reply["messages"];
    let mut hits = Vec::new();
    for raw in items(found, "matches")? {
        let Some(channel) = raw["channel"]["id"].as_str().filter(|id| names::is_channel(id)) else {
            continue;
        };
        s.names.learn_channel(&raw["channel"]);
        let mut hit = Message::parse(channel, raw)?;
        // Search results have no thread_ts, but their permalinks do.
        let link = raw["permalink"].as_str().unwrap_or_default();
        if let Ok(target) = target::parse(link)
            && let Spec::Message { thread: Some(thread), .. } = target.spec
        {
            hit.thread = Some(thread);
        }
        hits.push(hit);
    }
    if hits.is_empty() {
        out.note("empty", "0 hits; try other words. New messages may not be searchable yet.");
        return Ok(0);
    }
    if context == 0 {
        show(&mut s, hits, false, false, out);
    } else {
        search_context(&mut s, hits, context, out);
    }
    if found["paging"]["pages"].as_u64().unwrap_or(1) > page as u64 {
        let mut more = strings(&["search", query]);
        if n != 10 {
            more.extend(strings(&["-n", &n.to_string()]));
        }
        more.extend(strings(&["-p", &(page + 1).to_string()]));
        if context > 0 {
            more.extend(strings(&["-C", &context.to_string()]));
        }
        out.more(&app.with_workspace(more));
    }
    Ok(0)
}

fn search_context(s: &mut Session, mut hits: Vec<Message>, context: usize, out: &mut Out) {
    hits.iter_mut().for_each(|h| h.hit = true);
    let extra = hits.len().saturating_sub(CONTEXT_HITS);
    let around = parallel(&hits[..hits.len() - extra], |hit| surroundings(s, hit, context));
    let mut notes = Vec::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut around = around.into_iter();
    for hit in hits {
        let mut found = match around.next() {
            Some(Ok((found, None))) => found,
            Some(Ok((found, Some(note)))) => {
                notes.push(note);
                found
            }
            Some(Err(e)) => {
                notes.push(format!("no context for one hit: {}", e.message()));
                Vec::new()
            }
            None => Vec::new(),
        };
        found.retain(|m| m.ts != hit.ts);
        let same = |g: &&mut Group| {
            g.thread == hit.thread
                && g.messages.iter().any(|m| {
                    m.channel == hit.channel && (m.ts == hit.ts || found.iter().any(|f| f.ts == m.ts))
                })
        };
        let group = match groups.iter_mut().find(same) {
            Some(group) => group,
            None => {
                groups.push(Group { thread: hit.thread.clone(), messages: Vec::new() });
                let last = groups.len() - 1;
                &mut groups[last]
            }
        };
        let new: HashSet<String> = found.iter().map(|m| m.ts.clone()).collect();
        // Keep the copy that is marked as a hit.
        group.messages.retain(|m| m.ts != hit.ts && (m.hit || !new.contains(&m.ts)));
        let kept: HashSet<String> = group.messages.iter().map(|m| m.ts.clone()).collect();
        group.messages.extend(found.into_iter().filter(|m| !kept.contains(&m.ts)));
        group.messages.push(hit);
        sort(&mut group.messages);
    }
    // Issue all handles at once: each issue may wait for the clock.
    let sizes: Vec<(usize, bool)> = groups.iter().map(|g| (g.messages.len(), g.thread.is_some())).collect();
    let mut all: Vec<Message> = groups.into_iter().flat_map(|g| g.messages).collect();
    s.prepare(&mut all, false, out);
    let mut rest = all.as_slice();
    for (size, thread) in sizes {
        out.new_group();
        let (group, others) = rest.split_at(size);
        rest = others;
        let place = s.place(false, thread);
        for m in group {
            out.message(&place, m);
        }
    }
    if extra > 0 {
        notes.push(format!("context is shown for the first {CONTEXT_HITS} hits only"));
    }
    notes.dedup();
    for note in notes {
        out.note("context", &note);
    }
}

/// Messages before and after a hit, without claiming that distant ones are near.
fn surroundings(s: &Session, hit: &Message, n: usize) -> Result<(Vec<Message>, Option<String>)> {
    if let Some(root) = &hit.thread {
        let (all, complete) = thread(s, &hit.channel, root, None, None, THREAD_PAGES_AROUND)?;
        let Some(at) = all.iter().position(|m| m.ts == hit.ts).filter(|_| complete) else {
            return Ok((Vec::new(), Some("no context for a hit in a very long thread".into())));
        };
        return Ok((all[at.saturating_sub(n)..(at + n + 1).min(all.len())].to_vec(), None));
    }
    let (mut found, _) = history(s, &hit.channel, n, None, Some(&hit.ts))?;
    let seconds: u64 = hit.ts.split('.').next().and_then(|t| t.parse().ok()).unwrap_or(0);
    for window in [3600, 300] {
        let until = format!("{}.000000", seconds.saturating_add(window));
        let (after, rest) = history(s, &hit.channel, 100, Some(&hit.ts), Some(&until))?;
        if !rest {
            found.extend(after.into_iter().take(n));
            return Ok((found, None));
        }
    }
    Ok((found, Some("a channel is too busy to show what followed a hit".into())))
}

// ------------------------------------------------------------------ write

/// Replaces `<@name>` and `<#name>`. Names are checked one last time here.
fn resolve_mentions(s: &mut Session, text: &str) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut known: Vec<(String, String)> = Vec::new();
    for piece in mentions::split(text)? {
        let (mark, name) = match piece {
            Piece::Text(text) => {
                out.push_str(text);
                continue;
            }
            Piece::User(name) => ('@', name),
            Piece::Channel(name) => ('#', name),
        };
        let key = format!("{mark}{name}");
        let id = match known.iter().find(|(k, _)| *k == key) {
            Some((_, id)) => id.clone(),
            None => {
                let id = if mark == '@' { s.user_named(name, true)? } else { s.channel_named(name, true)? };
                known.push((key, id.clone()));
                id
            }
        };
        out.push_str(&format!("<{mark}{id}>"));
    }
    Ok(out)
}

/// The message after a write. Slack may leave out parts that did not change.
fn written(channel: &str, ts: &str, reply: &Value, before: Option<&Message>) -> Result<Message> {
    let mut raw = reply["message"].clone();
    if !raw.is_object() {
        return Err(Error::Local("Slack did not return the message".into()));
    }
    raw["ts"] = ts.into();
    if let Some(before) = before {
        for key in ["files", "attachments", "thread_ts"] {
            if raw.get(key).is_none() && before.raw.get(key).is_some() {
                raw[key] = before.raw[key].clone();
            }
        }
    }
    Message::parse(channel, &raw)
}

fn report(s: &mut Session, channel: &str, ts: &str, message: Result<Message>, out: &mut Out) {
    // Without blocks the content is not known exactly, so look at it once.
    let complete = message.ok().filter(|m| m.raw["blocks"].as_array().is_some_and(|b| !b.is_empty()));
    match complete.map_or_else(|| s.fetch(channel, ts), Ok) {
        Ok(message) => {
            let mut one = [message];
            s.prepare(&mut one, true, out);
            out.ok(&one[0]);
        }
        // It was posted. The full form works even though there is no handle.
        Err(_) => out.done(&format!("{channel}:{ts}"), channel, ts),
    }
}

fn post(app: &App, target: &str, text: &str, out: &mut Out) -> Result<u8> {
    let (mut s, spec, record) = app.open(target)?;
    let text = resolve_mentions(&mut s, text)?;
    let (channel, thread) = match s.find(spec, record, true)? {
        Found::Channel(channel) => (channel, None),
        Found::Message(aim) => {
            let root = s.root(&aim)?;
            (aim.channel, Some(root))
        }
    };
    s.settle()?;
    let mut params = vec![("channel", channel.as_str()), ("markdown_text", &text)];
    params.extend(thread.as_deref().map(|t| ("thread_ts", t)));
    let reply = s.call(Kind::Write, "chat.postMessage", &params)?;
    let channel = reply["channel"].as_str().filter(|c| names::is_channel(c)).unwrap_or(&channel);
    let Some(ts) = reply["ts"].as_str().filter(|t| render::valid_ts(t)) else {
        out.done("posted", channel, "");
        return Ok(0);
    };
    let message = written(channel, ts, &reply, None);
    report(&mut s, channel, ts, message, out);
    Ok(0)
}

/// Reads the message again and makes sure it is still what the caller saw.
fn unchanged(s: &mut Session, aim: &Aim, out: &mut Out) -> Result<Message> {
    let now = s.fetch(&aim.channel, &aim.ts)?;
    if aim.fingerprint.is_none_or(|f| f == now.fingerprint) {
        return Ok(now);
    }
    let mut one = [now];
    s.prepare(&mut one, false, out);
    let [now] = one;
    Err(Error::Conflict("this message was edited, so nothing was done".into(), Some(Box::new(now))))
}

/// Prints an error that may carry the current text of a message.
fn explain(s: &Session, error: Error, target: Option<&str>, out: &mut Out) -> u8 {
    let place: Place = s.place(false, false);
    out.error(&error, target, Some(&place));
    error.exit()
}

fn edit(app: &App, target: &str, change: Change, out: &mut Out) -> Result<u8> {
    let (mut s, spec, record) = app.open(target)?;
    let aim = s.message(spec, record)?;
    // Everything slow comes before the last look at the message.
    let change = match change {
        Change::All(text) => Change::All(Text::Literal(resolve_mentions(&mut s, &literal(text))?)),
        sub => sub,
    };
    s.settle()?;
    let before = match unchanged(&mut s, &aim, out) {
        Ok(before) => before,
        Err(error) => return Ok(explain(&s, error, None, out)),
    };
    let target = [("channel", aim.channel.as_str()), ("ts", &aim.ts)];
    let reply = match change {
        Change::Sub(old, new) => {
            let blocks = render::substitute(&before.raw, &old, &new)?.to_string();
            let text = before.raw["text"].as_str().unwrap_or_default().replacen(&old, &new, 1);
            let content = [("blocks", blocks.as_str()), ("text", &text)];
            s.call(Kind::Write, "chat.update", &[target, content].concat())?
        }
        Change::All(text) => {
            let text = literal(text);
            let content = [("markdown_text", text.as_str())];
            s.call(Kind::Write, "chat.update", &[&target[..], &content].concat())?
        }
    };
    let message = written(&aim.channel, &aim.ts, &reply, Some(&before));
    report(&mut s, &aim.channel, &aim.ts, message, out);
    Ok(0)
}

fn delete(app: &App, target: &str, out: &mut Out) -> std::result::Result<(), Failed> {
    let (mut s, spec, record) = app.open(target)?;
    let aim = s.message(spec, record)?;
    if let Err(error) = unchanged(&mut s, &aim, out) {
        return Err(Failed::Shown(explain(&s, error, Some(target), out)));
    }
    s.call(Kind::Write, "chat.delete", &[("channel", &aim.channel), ("ts", &aim.ts)])?;
    out.done(target, &aim.channel, &aim.ts);
    Ok(())
}

fn react(app: &App, target: &str, emoji: &str, remove: bool, out: &mut Out) -> Result<u8> {
    let (mut s, spec, record) = app.open(target)?;
    let aim = s.message(spec, record)?;
    let method = if remove { "reactions.remove" } else { "reactions.add" };
    s.call(Kind::Write, method, &[("channel", &aim.channel), ("timestamp", &aim.ts), ("name", emoji)])?;
    out.done(target, &aim.channel, &aim.ts);
    Ok(0)
}

// ------------------------------------------------------------ find and api

fn find(app: &App, text: &str, out: &mut Out) -> Result<u8> {
    let ws = token::choose(app.workspaces, app.wanted)?;
    let mut s = app.session(ws)?;
    let listed = s.names.is_listed(names::Kind::User) && s.names.is_listed(names::Kind::Channel);
    if !listed || s.names.search(text).is_empty() {
        s.list_everything()?;
    }
    s.save_names(out);
    let ids = s.names.search(text);
    for id in ids.iter().take(FIND_LIMIT) {
        if let Some(candidate) = s.candidate(id) {
            out.candidate(&candidate);
        }
    }
    if ids.is_empty() {
        out.note("empty", "no channel or person matches");
    } else if ids.len() > FIND_LIMIT {
        out.note("cut", &format!("{} more; use a longer text", ids.len() - FIND_LIMIT));
    }
    Ok(0)
}

fn api(
    app: &App,
    method: &str,
    params: &[(String, String)],
    body: Option<Text>,
    out: &mut Out,
) -> Result<u8> {
    let ws = token::choose(app.workspaces, app.wanted)?;
    let json = body.map(literal);
    if let Some(json) = &json
        && !serde_json::from_str::<Value>(json).is_ok_and(|v| v.is_object())
    {
        return Err(Error::Usage("--body must be one JSON object".into()));
    }
    let params: Vec<(&str, &str)> = params.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let body = json.as_deref().map_or(Body::Form(&params), Body::Json);
    let reply = app.client.send(&ws.token, Kind::Write, method, body)?;
    // The reply is passed on as text, so large numbers keep every digit.
    out.line(mask_json(&reply.text).trim_end());
    Ok(slack::failure(Kind::Write, method, &reply.json).map_or(0, |e| e.exit()))
}

// ------------------------------------------------------------------- auth

const MANIFEST: &str = include_str!("../slack-app-manifest.yaml");

/// The scopes are the only list items in the manifest.
fn scopes() -> Vec<&'static str> {
    MANIFEST.lines().filter_map(|l| l.trim().strip_prefix("- ")).collect()
}

fn link() -> String {
    let manifest = serde_json::json!({
        "display_information": {"name": "slka", "description": "Use Slack from local AI agents as yourself"},
        "oauth_config": {"scopes": {"user": scopes()}},
        "settings": {"org_deploy_enabled": false, "socket_mode_enabled": false, "token_rotation_enabled": false},
    });
    format!("https://api.slack.com/apps?new_app=1&manifest_json={}", slack::escape(&manifest.to_string()))
}

fn browse(url: &str) -> bool {
    let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(program).arg(url).status().is_ok_and(|s| s.success())
}

fn read_token(open: bool) -> Result<SecretToken> {
    let failed = |e: std::io::Error| Error::Auth(format!("cannot read the token: {e}"));
    let terminal = std::io::stdin().is_terminal();
    if !terminal {
        let mut text = String::new();
        std::io::stdin().lock().take(10_000).read_to_string(&mut text).map_err(failed)?;
        if !text.trim().is_empty() {
            return SecretToken::parse(&text);
        }
    }
    let link = link();
    eprintln!("1. Open:  {link}");
    eprintln!("   Create the app, then \"Install to Workspace\" and allow it.");
    eprintln!("2. Copy \"User OAuth Token\" (xoxp-...) from OAuth & Permissions.");
    if open && !browse(&link) {
        eprintln!("   (no browser could be opened here)");
    }
    // An AI agent started this. The token must not go through its conversation.
    if !terminal {
        return Err(Error::Auth(
            "ask the user to run `slka auth` in their own terminal and paste it there".into(),
        ));
    }
    SecretToken::parse(&rpassword::prompt_password("3. Paste it here (hidden): ").map_err(failed)?)
}

struct Who {
    ws: Workspace,
    team: String,
    user: String,
    missing: Vec<String>,
}

fn who(client: &Client, token: &SecretToken) -> Result<Who> {
    let reply = client.send(token, Kind::Read, "auth.test", Body::Form(&[]))?;
    if let Some(error) = slack::failure(Kind::Read, "auth.test", &reply.json) {
        return Err(error);
    }
    let field = |key: &str| reply.json[key].as_str().unwrap_or_default().to_string();
    let host = field("url").trim_start_matches("https://").split('.').next().unwrap_or_default().to_string();
    let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let ws = Workspace { team: field("team_id"), domain: host, user: field("user_id"), token: token.clone() };
    if !plain(&ws.team) || !plain(&ws.domain) || !plain(&ws.user) {
        return Err(Error::Network("auth.test: unexpected reply".into()));
    }
    let granted: Vec<&str> = reply.scopes.split([',', ' ']).filter(|s| !s.is_empty()).collect();
    let missing = scopes().into_iter().filter(|s| !granted.is_empty() && !granted.contains(s));
    Ok(Who { ws, team: field("team"), user: field("user"), missing: missing.map(str::to_string).collect() })
}

fn auth(global: &Global, check: bool, remove: bool, open: bool, out: &mut Out) -> Result<u8> {
    let home = home()?;
    if check || remove {
        let store = Store::open(&home, false)?;
        let all = store.as_ref().map(token::load).transpose()?.unwrap_or_default();
        let chosen = token::choose(&all, global.workspace.as_deref())?;
        if let (true, Some(store)) = (remove, &store) {
            token::remove(store, &chosen.team, Instant::now() + Duration::from_secs(5))?;
            out.line(&format!(
                "ok: removed the token for {}. It still works until you revoke it in Slack",
                chosen.domain
            ));
            return Ok(0);
        }
        let client = Client::new();
        let mut code = 0;
        for (i, ws) in all.iter().enumerate() {
            if global.workspace.is_some() && ws.team != chosen.team {
                continue;
            }
            let note = if i == 0 { " (default workspace)" } else { "" };
            match who(&client, &ws.token) {
                Ok(w) => out.auth(&format!("{} [{}]", w.team, ws.domain), &w.user, &w.missing, note),
                Err(error) => {
                    out.error(&error, Some(&ws.domain), None);
                    code = error.exit();
                }
            }
        }
        return Ok(code);
    }
    let token = read_token(open)?;
    let client = Client::new();
    let w = who(&client, &token)?;
    let store =
        Store::open(&home, true)?.ok_or_else(|| Error::Local("cannot create ~/.config/slka".into()))?;
    let first = token::add(&store, w.ws.clone(), client.deadline)?;
    let note =
        if first { " (default workspace)".to_string() } else { format!(" (use it with -w {})", w.ws.domain) };
    out.auth(&w.team, &w.user, &w.missing, &note);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_link_matches_the_manifest() {
        assert_eq!(scopes().len(), 29);
        assert!(scopes().contains(&"chat:write"));
        let link = link();
        assert!(link.contains("users.profile%3Awrite") && link.len() < 1200, "{}", link.len());
        for line in
            ["name: slka", "Use Slack from local AI agents as yourself", "token_rotation_enabled: false"]
        {
            assert!(MANIFEST.contains(line));
        }
    }
}
