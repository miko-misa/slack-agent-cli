//! One workspace during one command: calls, names, handles and finding targets.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

use crate::error::{Error, Result};
use crate::handles::{Handles, Record, SystemClock};
use crate::names::{self, Entry, Names};
use crate::out::{Out, Place};
use crate::render::{Message, clean_line};
use crate::slack::{Client, Kind};
use crate::store::Store;
use crate::target::{self, Candidate, Spec};
use crate::token::{self, Workspace};

const WORKERS: usize = 4;
/// People looked up one by one for display. The rest are shown as IDs.
const MAX_LOOKUPS: usize = 40;
const MAX_LIST_PAGES: usize = 30;

pub struct App<'a> {
    pub client: &'a Client,
    pub store: &'a Store,
    pub workspaces: &'a [Workspace],
    pub wanted: Option<&'a str>,
}

pub struct Session<'a> {
    pub app: &'a App<'a>,
    pub ws: &'a Workspace,
    pub names: Names,
    /// Names that decided where something will be sent.
    used: Vec<(names::Kind, String, String)>,
    /// Lists that were read by this command, so that they are not read twice.
    listed: Vec<names::Kind>,
}

/// A message to act on.
#[derive(Debug, Clone)]
pub struct Aim {
    pub channel: String,
    pub ts: String,
    /// The parent, `None` when this is not a reply. Unknown for typed timestamps.
    pub thread: Option<Option<String>>,
    /// What the handle's reader saw.
    pub fingerprint: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum Found {
    Channel(String),
    Message(Aim),
}

/// Runs a job for every item, a few at a time, and keeps the order.
pub fn parallel<T: Sync, R: Send>(items: &[T], job: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(items.len()) {
            scope.spawn(|| {
                while let Some((i, item)) = {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    items.get(i).map(|item| (i, item))
                } {
                    let result = job(item);
                    results.lock().unwrap_or_else(|e| e.into_inner()).push((i, result));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

impl<'a> App<'a> {
    /// Opens the workspace a target belongs to. A handle decides by itself; a URL
    /// decides when its workspace is registered; otherwise `-w` or the default.
    pub fn open(&'a self, text: &str) -> Result<(Session<'a>, Spec, Option<Record>)> {
        let target = target::parse(text)?;
        if let Spec::Handle(number) = target.spec {
            let handles = Handles { store: self.store, clock: &SystemClock };
            let record = handles.find(number)?.ok_or_else(|| {
                let shown = clean_line(text);
                Error::Target(
                    format!("{shown} is not known here any more. Read the message again"),
                    Vec::new(),
                )
            })?;
            let ws = self.workspaces.iter().find(|w| w.team == record.team);
            let ws = ws.ok_or_else(|| {
                Error::Auth("no token for the workspace of this handle. Run: slka auth".into())
            })?;
            if let Some(wanted) = self.wanted
                && token::choose(self.workspaces, Some(wanted))?.team != ws.team
            {
                return Err(Error::Auth(format!(
                    "this handle belongs to workspace {}, not {wanted}",
                    ws.domain
                )));
            }
            if ws.user != record.user {
                return Err(Error::Auth(
                    "this handle was made by another user of this workspace. Read the message again".into(),
                ));
            }
            return Ok((self.session(ws)?, target.spec, Some(record)));
        }
        let by_url = target.domain.and_then(|d| self.workspaces.iter().find(|w| w.domain == d));
        let ws = match (by_url, self.wanted) {
            (Some(ws), Some(wanted)) if token::choose(self.workspaces, Some(wanted))?.team != ws.team => {
                return Err(Error::Auth(format!(
                    "this link belongs to workspace {}, not {wanted}",
                    ws.domain
                )));
            }
            (Some(ws), _) => ws,
            (None, wanted) => token::choose(self.workspaces, wanted)?,
        };
        Ok((self.session(ws)?, target.spec, None))
    }

    pub fn session(&'a self, ws: &'a Workspace) -> Result<Session<'a>> {
        let names = Names::load(self.store, &ws.team, &ws.user)?;
        Ok(Session { app: self, ws, names, used: Vec::new(), listed: Vec::new() })
    }

    /// `-w NAME` for commands that are printed to be run again.
    pub fn with_workspace(&self, mut args: Vec<String>) -> Vec<String> {
        if let Some(wanted) = self.wanted {
            args.extend(["-w".to_string(), wanted.to_string()]);
        }
        args
    }
}

impl<'a> Session<'a> {
    pub fn call(&self, kind: Kind, method: &str, params: &[(&str, &str)]) -> Result<Value> {
        self.app.client.call(&self.ws.token, kind, method, params)
    }

    pub fn place(&self, full: bool, thread: bool) -> Place<'_> {
        Place { team: &self.ws.team, names: &self.names, full, thread }
    }

    /// Saves names. If that fails, the output shows IDs instead.
    pub fn save_names(&mut self, out: &mut Out) {
        if let Err(e) = self.names.save(self.app.store, self.app.client.deadline) {
            out.note("names", e.message());
        }
    }

    /// The last check before something is sent to a name. Another process may have
    /// learned meanwhile that the name fits somebody else too.
    pub fn settle(&mut self) -> Result<()> {
        if self.used.is_empty() {
            return Ok(());
        }
        self.names
            .merge(self.app.store, self.app.client.deadline)
            .map_err(|e| Error::Local(format!("{}. Names are not safe to use now; use IDs", e.message())))?;
        for (kind, name, id) in &self.used {
            let ids = self.names.who(*kind, name);
            if ids != [id.as_str()] || !self.names.has(id, name) {
                return Err(self.several(name, &ids));
            }
        }
        Ok(())
    }

    // ----------------------------------------------------------- messages

    /// Gives handles to messages and looks up the names they mention.
    pub fn prepare(&mut self, messages: &mut [Message], full: bool, out: &mut Out) {
        // Names can mention a DM partner, so look twice.
        for _ in 0..2 {
            for m in messages.iter() {
                m.body(&self.names, full);
                m.author(&self.names);
                self.names.place(&m.channel);
            }
            if !self.look_up_missing() {
                break;
            }
        }
        self.save_names(out);
        let records: Vec<Record> = messages.iter().map(|m| m.record(&self.ws.team, &self.ws.user)).collect();
        let handles = Handles { store: self.app.store, clock: &SystemClock };
        let issued = handles.issue(&records, self.app.client.deadline);
        for (m, number) in messages.iter_mut().zip(issued.numbers) {
            m.number = number;
        }
        if let Some(problem) = issued.problem {
            out.note("handles", &problem);
        }
    }

    /// Returns false when there was nothing to look up.
    fn look_up_missing(&mut self) -> bool {
        let mut ids = self.names.take_missing();
        ids.retain(|id| names::is_user(id) || names::is_channel(id));
        ids.truncate(MAX_LOOKUPS);
        let found = parallel(&ids, |id| self.info(id));
        for info in found.iter().flatten() {
            self.learn(info);
        }
        !ids.is_empty()
    }

    fn info(&self, id: &str) -> Result<Value> {
        if names::is_user(id) {
            self.call(Kind::Read, "users.info", &[("user", id)])
        } else {
            self.call(Kind::Read, "conversations.info", &[("channel", id)])
        }
    }

    fn learn(&mut self, info: &Value) {
        self.names.learn_user(&info["user"]);
        self.names.learn_channel(&info["channel"]);
    }

    /// Reads exactly one message.
    pub fn fetch(&self, channel: &str, ts: &str) -> Result<Message> {
        let gone = || Error::Target("there is no such message; it may have been deleted".into(), Vec::new());
        let params = [("channel", channel), ("ts", ts), ("limit", "1"), ("inclusive", "true")];
        let reply = match self.call(Kind::Read, "conversations.replies", &params) {
            Err(Error::Slack { error, .. }) if error == "thread_not_found" => return Err(gone()),
            other => other?,
        };
        let raw = reply["messages"].as_array().and_then(|all| all.iter().find(|m| m["ts"] == ts));
        Message::parse(channel, raw.ok_or_else(gone)?)
    }

    /// Finds the parent of a message when it is not known yet.
    pub fn root(&self, aim: &Aim) -> Result<String> {
        let thread = match &aim.thread {
            Some(thread) => thread.clone(),
            None => self.fetch(&aim.channel, &aim.ts)?.thread,
        };
        Ok(thread.unwrap_or_else(|| aim.ts.clone()))
    }

    // ------------------------------------------------------------- targets

    /// Finds the conversation or message. `certain` means the result is about to
    /// receive something, so a name must still belong to the same ID.
    pub fn find(&mut self, spec: Spec, record: Option<Record>, certain: bool) -> Result<Found> {
        Ok(match spec {
            Spec::ChannelId(id) => Found::Channel(id),
            Spec::ChannelName(name) => Found::Channel(self.channel_named(&name, certain)?),
            Spec::UserId(id) => Found::Channel(self.dm(&id)?),
            Spec::UserName(name) => {
                let id = self.user_named(&name, certain)?;
                Found::Channel(self.dm(&id)?)
            }
            Spec::Message { channel, ts, thread } => {
                let thread = thread.map(Some);
                Found::Message(Aim { channel, ts, thread, fingerprint: None })
            }
            Spec::File(_) => {
                return Err(Error::Target(
                    "this is a file. Save it with: slka download ID".into(),
                    Vec::new(),
                ));
            }
            Spec::Handle(_) => {
                let r = record.ok_or_else(|| Error::Local("a handle without a record".into()))?;
                let (thread, fingerprint) = (Some(r.thread), Some(r.fingerprint));
                Found::Message(Aim { channel: r.channel, ts: r.ts, thread, fingerprint })
            }
        })
    }

    pub fn message(&mut self, spec: Spec, record: Option<Record>) -> Result<Aim> {
        match spec {
            Spec::Handle(_) | Spec::Message { .. } => match self.find(spec, record, true)? {
                Found::Message(aim) => Ok(aim),
                Found::Channel(_) => Err(Error::Target("not a message".into(), Vec::new())),
            },
            _ => Err(Error::Target("this needs a message: a handle or a message link".into(), Vec::new())),
        }
    }

    fn dm(&mut self, user: &str) -> Result<String> {
        if let Some(channel) = self.names.dm_with(user) {
            return Ok(channel);
        }
        // Opening an open conversation changes nothing, so it may be retried.
        let reply = self.call(Kind::Read, "conversations.open", &[("users", user)])?;
        let channel = reply["channel"]["id"].as_str().filter(|id| names::is_channel(id));
        let channel = channel.ok_or_else(|| Error::Network("conversations.open: no channel".into()))?;
        self.names.learn_dm(channel, user);
        Ok(channel.to_string())
    }

    pub fn user_named(&mut self, name: &str, certain: bool) -> Result<String> {
        // Somebody who joined after the last listing is found by listing again.
        let known = !self.names.who(names::Kind::User, name).is_empty();
        if !(known && self.names.is_listed(names::Kind::User)) {
            self.list_users()?;
        }
        self.named(names::Kind::User, name, certain)
    }

    pub fn channel_named(&mut self, name: &str, certain: bool) -> Result<String> {
        if self.names.who(names::Kind::Channel, name).is_empty() {
            self.list_my_channels()?;
        }
        if self.names.who(names::Kind::Channel, name).is_empty() {
            self.list_all_channels()?;
        }
        self.named(names::Kind::Channel, name, certain)
    }

    fn named(&mut self, kind: names::Kind, name: &str, certain: bool) -> Result<String> {
        let found = self.one_with_name(kind, name, certain);
        match &found {
            Ok(id) => self.used.push((kind, name.to_string(), id.clone())),
            // Remember what was learned, or the next try would start over. The
            // error matters more than a failure to save.
            Err(_) => drop(self.names.save(self.app.store, self.app.client.deadline)),
        }
        found
    }

    /// Turns a name into the one ID it fits, or stops with candidates. It never
    /// moves from one ID to another by itself.
    fn one_with_name(&mut self, kind: names::Kind, name: &str, certain: bool) -> Result<String> {
        let ids = self.names.who(kind, name);
        let [id] = ids.as_slice() else {
            return Err(if ids.is_empty() { self.no_match(kind, name) } else { self.several(name, &ids) });
        };
        let id = id.clone();
        if certain || !self.names.is_fresh(&id) {
            let info = self.info(&id)?;
            self.learn(&info);
        }
        if self.names.has(&id, name) {
            return Ok(id);
        }
        // Renamed. Find who has the name now, and let the caller choose.
        match kind {
            names::Kind::User => self.list_users()?,
            names::Kind::Channel => self.list_my_channels()?,
        }
        let ids = self.names.who(kind, name);
        Err(self.several(name, &ids))
    }

    fn several(&self, name: &str, ids: &[String]) -> Error {
        let candidates = ids.iter().take(10).filter_map(|id| self.candidate(id)).collect();
        Error::Target(format!("{} fits, or used to fit, these. Use the ID", clean_line(name)), candidates)
    }

    fn no_match(&self, kind: names::Kind, name: &str) -> Error {
        let wanted =
            |id: &String| if kind == names::Kind::User { names::is_user(id) } else { names::is_channel(id) };
        let close: Vec<String> = self.names.search(name).into_iter().filter(wanted).take(5).collect();
        let what = if kind == names::Kind::User { "person" } else { "channel" };
        let hint = if close.is_empty() { "" } else { ". Similar names:" };
        let candidates = close.iter().filter_map(|id| self.candidate(id)).collect();
        Error::Target(format!("no {what} is called {}{hint}", clean_line(name)), candidates)
    }

    pub fn candidate(&self, id: &str) -> Option<Candidate> {
        let (kind, name, detail) = match self.names.get(id)? {
            Entry::User { names, gone } => {
                let name = self.names.user(id).unwrap_or_else(|| names[0].clone());
                let rest: Vec<&str> = names.iter().filter(|n| **n != name).map(String::as_str).collect();
                let mut detail = rest.join(", ");
                if *gone {
                    detail.push_str(" (deactivated)");
                }
                ("user", name, detail.trim().to_string())
            }
            Entry::Channel { name } => ("channel", name.clone(), String::new()),
            Entry::Dm { .. } => return None,
        };
        Some(Candidate { kind, id: id.to_string(), name, detail })
    }

    // --------------------------------------------------------------- lists

    pub fn list_users(&mut self) -> Result<()> {
        if self.listed.contains(&names::Kind::User) {
            return Ok(());
        }
        if !self.pages("users.list", &[], "members", Names::learn_user)? {
            return Err(Error::Target(
                "this workspace has too many people to look up names. Use the ID, or search from:".into(),
                Vec::new(),
            ));
        }
        self.names.mark_listed(names::Kind::User);
        self.listed.push(names::Kind::User);
        Ok(())
    }

    fn list_my_channels(&mut self) -> Result<()> {
        let params = [("types", "public_channel,private_channel,mpim"), ("exclude_archived", "true")];
        self.pages("users.conversations", &params, "channels", Names::learn_channel).map(drop)
    }

    fn list_all_channels(&mut self) -> Result<()> {
        if self.listed.contains(&names::Kind::Channel) {
            return Ok(());
        }
        let params = [("types", "public_channel"), ("exclude_archived", "true")];
        if self.pages("conversations.list", &params, "channels", Names::learn_channel)? {
            self.names.mark_listed(names::Kind::Channel);
        }
        self.listed.push(names::Kind::Channel);
        Ok(())
    }

    /// Lists people and channels again.
    pub fn list_everything(&mut self) -> Result<()> {
        self.list_users()?;
        self.list_my_channels()?;
        self.list_all_channels()
    }

    /// Reads every page. Returns false when there were too many.
    fn pages(
        &mut self,
        method: &str,
        params: &[(&str, &str)],
        key: &str,
        learn: impl Fn(&mut Names, &Value),
    ) -> Result<bool> {
        let mut cursor = String::new();
        for _ in 0..MAX_LIST_PAGES {
            let mut params = params.to_vec();
            params.push(("limit", "1000"));
            if !cursor.is_empty() {
                params.push(("cursor", &cursor));
            }
            let reply = self.call(Kind::Read, method, &params)?;
            let items = reply[key].as_array();
            let items = items.ok_or_else(|| Error::Network(format!("{method}: the reply has no {key}")))?;
            items.iter().for_each(|item| learn(&mut self.names, item));
            cursor = reply["response_metadata"]["next_cursor"].as_str().unwrap_or_default().to_string();
            if cursor.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
