//! Names of people and channels (docs/DESIGN.md 8.1 and chapter 10).
//!
//! Names are shown instead of IDs because they cost fewer tokens. To keep a name
//! from silently moving to somebody else, the file also remembers which IDs used
//! a name before, and a name that fits more than one ID is never used.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Instant, SystemTime};

use serde_json::Value;

use crate::error::Result;
use crate::render::{clean_line, clean_name};
use crate::store::Store;

const FILE: &str = "names";
const FRESH: u64 = 7 * 24 * 3600;

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    /// Display name first, then the full name and the user name.
    User {
        names: Vec<String>,
        gone: bool,
    },
    Channel {
        name: String,
    },
    /// A direct message channel and the person on the other side. It belongs to
    /// one registered user: for somebody else the same channel has another partner.
    Dm {
        user: String,
    },
}

impl Entry {
    fn names(&self) -> &[String] {
        match self {
            Entry::User { names, .. } => names,
            Entry::Channel { name } => std::slice::from_ref(name),
            Entry::Dm { .. } => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    User,
    Channel,
}

#[derive(Debug, Default)]
pub struct Names {
    team: String,
    /// The user whose token is registered.
    me: String,
    entries: BTreeMap<String, (u64, Entry)>,
    /// Names an ID had before: (name, ID).
    old: BTreeSet<(String, String)>,
    /// When every user or channel was last listed.
    listed: BTreeMap<Kind, u64>,
    changed: bool,
    /// Saving failed. A name that is not remembered could belong to somebody else
    /// the next time, so only IDs are shown.
    unsaved: bool,
    /// IDs that were needed for display and are not known.
    missing: Mutex<BTreeSet<String>>,
}

pub fn is_user(id: &str) -> bool {
    id.starts_with(['U', 'W']) && is_id(id)
}

pub fn is_channel(id: &str) -> bool {
    id.starts_with(['C', 'G', 'D']) && is_id(id)
}

/// A file ID. It becomes part of a path, so its length is limited too.
pub fn is_file(id: &str) -> bool {
    id.starts_with('F') && id.len() <= 21 && is_id(id)
}

fn is_id(id: &str) -> bool {
    id.len() >= 8 && id.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs()
}

impl Names {
    fn empty(team: &str, me: &str) -> Names {
        Names { team: team.to_string(), me: me.to_string(), ..Names::default() }
    }

    pub fn load(store: &Store, team: &str, me: &str) -> Result<Names> {
        let mut names = Names::empty(team, me);
        for line in store.read(FILE)?.lines() {
            if names.owns(line) {
                names.read_line(line);
            }
        }
        Ok(names)
    }

    /// False for lines of other workspaces and for other users' DMs.
    fn owns(&self, line: &str) -> bool {
        let mut f = line.split('\t');
        f.next() == Some(&self.team) && (f.next() != Some("dm") || f.next_back() == Some(&self.me))
    }

    fn read_line(&mut self, line: &str) -> Option<()> {
        let mut f = line.split('\t').skip(1);
        let (kind, id, seen) = (f.next()?, f.next()?.to_string(), f.next()?.parse().ok()?);
        let mut rest: Vec<String> = f.map(str::to_string).collect();
        if kind != "dm" && kind != "old" {
            rest.retain(|name| !is_id(name));
        }
        let first = rest.first().cloned();
        let entry = match kind {
            "user" | "gone" if first.is_some() => Entry::User { names: rest, gone: kind == "gone" },
            "channel" => Entry::Channel { name: first? },
            "dm" => Entry::Dm { user: first? },
            "old" => {
                self.old.insert((first?, id));
                return Some(());
            }
            "listed" => {
                let kind = if id == "users" { Kind::User } else { Kind::Channel };
                self.listed.insert(kind, seen);
                return Some(());
            }
            _ => return None,
        };
        self.entries.insert(id, (seen, entry));
        Some(())
    }

    fn write(&self) -> String {
        let mut out = String::new();
        let mut line = |kind: &str, id: &str, seen: u64, rest: &[String]| {
            out.push_str(&format!("{}\t{kind}\t{id}\t{seen}\t{}\n", self.team, rest.join("\t")));
        };
        for (id, (seen, entry)) in &self.entries {
            match entry {
                Entry::User { names, gone } => line(if *gone { "gone" } else { "user" }, id, *seen, names),
                Entry::Channel { name } => line("channel", id, *seen, std::slice::from_ref(name)),
                Entry::Dm { user } => line("dm", id, *seen, &[user.clone(), self.me.clone()]),
            }
        }
        for (name, id) in &self.old {
            line("old", id, 0, std::slice::from_ref(name));
        }
        for (kind, seen) in &self.listed {
            line("listed", if *kind == Kind::User { "users" } else { "channels" }, *seen, &[]);
        }
        out
    }

    /// Saves new names. If that fails, only IDs are shown from now on.
    pub fn save(&mut self, store: &Store, deadline: Instant) -> Result<()> {
        if !self.changed {
            return Ok(());
        }
        let saved = self.merge(store, deadline);
        self.unsaved = saved.is_err();
        saved
    }

    /// Saves what this process learned, and takes over what others saved meanwhile.
    pub fn merge(&mut self, store: &Store, deadline: Instant) -> Result<()> {
        let _lock = store.lock(deadline)?;
        let text = store.read(FILE)?;
        let mut merged = Names::empty(&self.team, &self.me);
        let mut others = String::new();
        for line in text.lines() {
            if merged.owns(line) {
                merged.read_line(line);
            } else if !line.is_empty() {
                others.push_str(line);
                others.push('\n');
            }
        }
        merged.old.append(&mut self.old.clone());
        for (id, (seen, entry)) in &self.entries {
            merged.put(id, *seen, entry.clone());
        }
        for (kind, seen) in &self.listed {
            let at = merged.listed.entry(*kind).or_default();
            *at = (*at).max(*seen);
        }
        store.replace(FILE, &(others + &merged.write()))?;
        self.entries = merged.entries;
        self.old = merged.old;
        self.listed = merged.listed;
        self.changed = false;
        Ok(())
    }

    /// The newer entry wins. Names that are no longer used are remembered.
    fn put(&mut self, id: &str, seen: u64, entry: Entry) {
        let (new, old) = match self.entries.remove(id) {
            Some((s, e)) if s > seen => ((s, e), Some(entry)),
            Some((_, e)) => ((seen, entry), Some(e)),
            None => ((seen, entry), None),
        };
        for name in old.iter().flat_map(Entry::names) {
            if !new.1.names().contains(name) {
                self.old.insert((name.clone(), id.to_string()));
            }
        }
        self.entries.insert(id.to_string(), new);
    }

    fn learn(&mut self, id: &str, entry: Entry) {
        // Do not rewrite the file only to say that nothing changed.
        let recent = |seen: u64| now().saturating_sub(seen) < FRESH / 7;
        if self.entries.get(id).is_some_and(|(seen, old)| *old == entry && recent(*seen)) {
            return;
        }
        self.put(id, now(), entry);
        self.changed = true;
    }

    /// Takes a user object from `users.info` or `users.list`.
    pub fn learn_user(&mut self, user: &Value) {
        let Some(id) = user["id"].as_str().filter(|id| is_user(id)) else { return };
        let profile = &user["profile"];
        let mut names: Vec<String> = Vec::new();
        for name in [&profile["display_name"], &profile["real_name"], &user["real_name"], &user["name"]] {
            // A name that reads like an ID would be taken for that ID in a mention.
            if let Some(name) = name.as_str().and_then(clean_name)
                && !is_id(&name)
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
        if !names.is_empty() {
            self.learn(id, Entry::User { names, gone: user["deleted"] == true });
        }
    }

    /// Takes a channel object from any `conversations.*` method or from search.
    pub fn learn_channel(&mut self, channel: &Value) {
        let Some(id) = channel["id"].as_str().filter(|id| is_channel(id)) else { return };
        let user = channel["user"].as_str().or_else(|| channel["name"].as_str().filter(|n| is_user(n)));
        if channel["is_im"] == true || id.starts_with('D') {
            if let Some(user) = user.filter(|u| is_user(u)) {
                self.learn(id, Entry::Dm { user: user.to_string() });
            }
        } else if let Some(name) = channel["name"].as_str().and_then(clean_name).filter(|n| !is_id(n)) {
            self.learn(id, Entry::Channel { name });
        }
    }

    pub fn learn_dm(&mut self, channel: &str, user: &str) {
        self.learn(channel, Entry::Dm { user: user.to_string() });
    }

    pub fn mark_listed(&mut self, kind: Kind) {
        self.listed.insert(kind, now());
        self.changed = true;
    }

    pub fn is_listed(&self, kind: Kind) -> bool {
        self.listed.get(&kind).is_some_and(|seen| now().saturating_sub(*seen) < FRESH)
    }

    pub fn is_fresh(&self, id: &str) -> bool {
        self.entries.get(id).is_some_and(|(seen, _)| now().saturating_sub(*seen) < FRESH)
    }

    /// Every ID that has or had exactly this name.
    pub fn who(&self, kind: Kind, name: &str) -> Vec<String> {
        let fits = |entry: &Entry| match kind {
            Kind::User => matches!(entry, Entry::User { .. }),
            Kind::Channel => matches!(entry, Entry::Channel { .. }),
        };
        let current =
            self.entries.iter().filter(|(_, (_, e))| fits(e) && e.names().iter().any(|n| n == name));
        let mut ids: BTreeSet<String> = current.map(|(id, _)| id.clone()).collect();
        let wanted = |id: &str| if kind == Kind::User { is_user(id) } else { is_channel(id) };
        ids.extend(self.old.iter().filter(|(n, id)| n == name && wanted(id)).map(|(_, id)| id.clone()));
        ids.into_iter().collect()
    }

    /// True when the ID has this name now, as far as is known.
    pub fn has(&self, id: &str, name: &str) -> bool {
        self.entries.get(id).is_some_and(|(_, e)| e.names().iter().any(|n| n == name))
    }

    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.entries.get(id).map(|(_, e)| e)
    }

    pub fn dm_with(&self, user: &str) -> Option<String> {
        let found = self.entries.iter().find(|(_, (_, e))| matches!(e, Entry::Dm { user: u } if u == user));
        found.map(|(id, _)| id.clone())
    }

    /// IDs whose name or ID contains the text, the best matches first. Spaces and
    /// case do not matter: 鈴木花子 finds 鈴木 花子.
    pub fn search(&self, text: &str) -> Vec<String> {
        let plain = |s: &str| s.to_lowercase().split_whitespace().collect::<String>();
        let text = plain(text.trim_start_matches(['#', '@']));
        let mut found: Vec<(u8, &String, &String)> = Vec::new();
        for (id, (_, entry)) in &self.entries {
            let score = |n: &String| {
                let n = plain(n);
                if n == text {
                    Some(0)
                } else if n.starts_with(&text) {
                    Some(1)
                } else {
                    n.contains(&text).then_some(2)
                }
            };
            let best = entry.names().iter().filter_map(score).min();
            let best = best.or_else(|| (id.to_lowercase() == text && !entry.names().is_empty()).then_some(0));
            if let Some(best) = best {
                found.push((best, &entry.names()[0], id));
            }
        }
        found.sort();
        found.into_iter().map(|(_, _, id)| id.clone()).collect()
    }

    fn missing(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.missing.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn need(&self, id: &str) {
        if !self.is_fresh(id) {
            self.missing().insert(id.to_string());
        }
    }

    /// IDs asked for since the last call that should be looked up.
    pub fn take_missing(&self) -> Vec<String> {
        std::mem::take(&mut *self.missing()).into_iter().collect()
    }

    /// The name of a person, for display: the first that nobody else has or had.
    pub fn user(&self, id: &str) -> Option<String> {
        self.need(id);
        let names = self.shown(id)?.names();
        names.iter().find(|name| self.who(Kind::User, name) == [id]).or(names.first()).cloned()
    }

    /// True for the user whose token is registered.
    pub fn is_me(&self, id: Option<&str>) -> bool {
        id == Some(&self.me)
    }

    fn shown(&self, id: &str) -> Option<&Entry> {
        self.get(id).filter(|_| !self.unsaved)
    }

    /// `<@sato>`, or `<@U…>` when the name does not fit exactly one person.
    pub fn mention(&self, id: &str) -> String {
        match self.user(id) {
            Some(name) if self.who(Kind::User, &name).len() == 1 => format!("<@{name}>"),
            _ => format!("<@{}>", clean_line(id)),
        }
    }

    pub fn channel_mention(&self, id: &str) -> String {
        self.need(id);
        match self.shown(id) {
            Some(Entry::Channel { name }) if self.who(Kind::Channel, name).len() == 1 => format!("<#{name}>"),
            _ => format!("<#{}>", clean_line(id)),
        }
    }

    /// How the user would type this place: `general`, `@sato` or an ID.
    pub fn place(&self, id: &str) -> String {
        self.need(id);
        match self.shown(id) {
            Some(Entry::Channel { name }) if self.who(Kind::Channel, name).len() == 1 => name.clone(),
            Some(Entry::Dm { user }) => {
                let name = self.user(user).filter(|name| self.who(Kind::User, name).len() == 1);
                format!("@{}", name.unwrap_or_else(|| user.clone()))
            }
            _ => id.to_string(),
        }
    }

    #[cfg(test)]
    pub fn sample(users: &[(&str, &str)], channels: &[(&str, &str)]) -> Names {
        let mut names = Names::empty("T1", "U0000009");
        for (id, name) in users {
            names.put(id, now(), Entry::User { names: vec![name.to_string()], gone: false });
        }
        for (id, name) in channels {
            names.put(id, now(), Entry::Channel { name: name.to_string() });
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{Home, soon};
    use serde_json::json;

    fn load(store: &Store, team: &str, me: &str) -> Names {
        Names::load(store, team, me).unwrap()
    }

    fn user(id: &str, display: &str) -> Value {
        json!({"id": id, "name": format!("login{id}"), "profile": {"display_name": display, "real_name": ""}})
    }

    #[test]
    fn a_renamed_person_keeps_a_claim_on_the_old_name() {
        let home = Home::new();
        let store = home.store();
        let mut names = load(&store, "T1", "U0000009");
        names.learn_user(&user("U0000001", "sato"));
        names.save(&store, soon()).unwrap();
        assert_eq!(names.mention("U0000001"), "<@sato>");
        // U1 is renamed and U2 takes the name.
        names.learn_user(&user("U0000001", "sato2"));
        names.learn_user(&user("U0000002", "sato"));
        assert_eq!(names.who(Kind::User, "sato"), ["U0000001", "U0000002"]);
        assert_eq!(names.mention("U0000002"), "<@loginU0000002>");
        names.save(&store, soon()).unwrap();
        let again = load(&store, "T1", "U0000009");
        assert_eq!(again.who(Kind::User, "sato"), ["U0000001", "U0000002"]);
        assert_eq!(again.who(Kind::User, "sato2"), ["U0000001"]);
    }

    #[test]
    fn parallel_saves_keep_each_other() {
        let home = Home::new();
        let store = home.store();
        let mut a = load(&store, "T1", "U0000009");
        let mut b = load(&store, "T1", "U0000009");
        let mut other = load(&store, "T2", "U0000009");
        a.learn_user(&user("U0000001", "sato"));
        b.learn_user(&user("U0000002", "sato"));
        b.learn_channel(&json!({"id": "C0000001", "name": "general"}));
        b.mark_listed(Kind::User);
        other.learn_user(&user("U0000003", "sato"));
        a.save(&store, soon()).unwrap();
        b.save(&store, soon()).unwrap();
        other.save(&store, soon()).unwrap();
        let all = load(&store, "T1", "U0000009");
        assert_eq!(all.who(Kind::User, "sato").len(), 2);
        assert_eq!(all.who(Kind::Channel, "general"), ["C0000001"]);
        assert!(all.is_listed(Kind::User) && !all.is_listed(Kind::Channel));
        assert_eq!(load(&store, "T2", "U0000009").who(Kind::User, "sato"), ["U0000003"]);
    }

    #[test]
    fn hostile_names_cannot_break_the_file() {
        let home = Home::new();
        let store = home.store();
        let mut names = load(&store, "T1", "U0000009");
        names.learn_user(&user("U0000001", "a\tb\nT1\tuser\tU0000009\t9\tevil"));
        names.learn_user(&user("U0000002", &crate::token::tests::fake("p", 1)));
        // A display name that is somebody else's ID is not used.
        names.learn_user(&user("U0000003", "U0000002"));
        names.learn_user(&json!({"id": "x\ty", "name": "z"}));
        names.save(&store, soon()).unwrap();
        let again = load(&store, "T1", "U0000009");
        assert_eq!(again.user("U0000001").unwrap(), "a b T1 user U0000009 9 evil");
        assert_eq!(again.user("U0000002").unwrap(), "[masked]");
        assert_eq!(again.mention("U0000003"), "<@loginU0000003>");
        let mut older = Names::empty("T1", "U0000009");
        older.read_line("T1\tuser\tU0000005\t9999999999\tU0000002\treal");
        assert_eq!(older.mention("U0000005"), "<@real>");
        assert_eq!(again.user("U0000009"), None);
        assert_eq!(again.take_missing(), ["U0000009"]);
    }

    #[test]
    fn a_dm_belongs_to_the_user_who_opened_it() {
        let home = Home::new();
        let store = home.store();
        let mut a = load(&store, "T1", "U000000A");
        a.learn_dm("D0000001", "U000000B");
        a.save(&store, soon()).unwrap();
        let mut b = load(&store, "T1", "U000000B");
        assert_eq!(b.dm_with("U000000B"), None);
        b.learn_dm("D0000001", "U000000A");
        b.save(&store, soon()).unwrap();
        assert_eq!(load(&store, "T1", "U000000A").dm_with("U000000B").as_deref(), Some("D0000001"));
        assert_eq!(load(&store, "T1", "U000000B").dm_with("U000000A").as_deref(), Some("D0000001"));
    }

    #[test]
    fn names_that_could_not_be_saved_are_not_shown() {
        let home = Home::new();
        let store = home.store();
        std::fs::create_dir(store.path(FILE)).unwrap();
        let mut names = Names::sample(&[], &[]);
        names.learn_user(&user("U0000001", "sato"));
        names.learn_channel(&json!({"id": "C0000001", "name": "general"}));
        names.learn_dm("D0000001", "U0000001");
        assert_eq!(names.mention("U0000001"), "<@sato>");
        assert!(names.save(&store, soon()).is_err());
        assert_eq!(names.user("U0000001"), None);
        assert_eq!(names.mention("U0000001"), "<@U0000001>");
        assert_eq!(names.channel_mention("C0000001"), "<#C0000001>");
        assert_eq!(
            (names.place("C0000001"), names.place("D0000001")),
            ("C0000001".into(), "D0000001".into())
        );
    }

    #[test]
    fn finds_people_and_places() {
        let mut names =
            Names::sample(&[("U0000001", "Sato"), ("U0000002", "satoshi")], &[("C0000001", "my-sato")]);
        names.learn_dm("D0000001", "U0000001");
        assert_eq!(names.search("@sato"), ["U0000001", "U0000002", "C0000001"]);
        assert_eq!(names.search("c0000001"), ["C0000001"]);
        assert_eq!(names.place("D0000001"), "@Sato");
        assert_eq!(names.place("C0000001"), "my-sato");
        assert_eq!(names.dm_with("U0000001").as_deref(), Some("D0000001"));
    }
}
