//! Message handles such as `RiverStoneCloud` (docs/DESIGN.md chapter 7).
//!
//! A handle is a number written as three or four words. The invariant that keeps
//! an old handle from ever naming another message is:
//!
//! * a number is shown only after the clock has passed it, and
//! * a new number is always later than the clock at the time the lock was taken.
//!
//! So numbers do not repeat even if the table is lost, damaged or restored from a
//! backup. The table only answers "which message was this?".

use std::collections::HashMap;
use std::io::Write;
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};

use crate::error::Result;
use crate::store::Store;

const FILE: &str = "handles";
/// Numbers count 5 ms ticks since 2026-12-01T00:00:00Z.
const EPOCH: Duration = Duration::from_secs(1_796_083_200);
const TICK_MS: u128 = 5;
/// A table this far ahead of the clock means the clock went back.
const AHEAD: u64 = 1000 / TICK_MS as u64;
const MAX_BYTES: usize = 2 << 20;

// The words, their order and these constants must never change: old handles
// would turn into other messages. Each pair is a multiplier and its inverse.
const WORD_BITS: u32 = 11;
const SHORT: Scramble = Scramble { bits: 33, by: 5_308_871_539, back: 7_516_088_763 };
const LONG: Scramble = Scramble { bits: 44, by: 10_872_568_911_861, back: 1_693_535_116_381 };

static WORDS: LazyLock<Vec<&str>> = LazyLock::new(|| include_str!("words.txt").lines().collect());

struct Scramble {
    bits: u32,
    by: u64,
    back: u64,
}

impl Scramble {
    fn times(&self, n: u64, factor: u64) -> u64 {
        n.wrapping_mul(factor) & ((1 << self.bits) - 1)
    }
}

/// `None` when the number does not fit, about 2,700 years from now.
pub fn encode(number: u64) -> Option<String> {
    let scheme = [SHORT, LONG].into_iter().find(|s| number >> s.bits == 0)?;
    let mixed = scheme.times(number, scheme.by);
    let mut out = String::new();
    for shift in (0..scheme.bits).step_by(WORD_BITS as usize).rev() {
        out.push_str(WORDS[(mixed >> shift) as usize & ((1 << WORD_BITS) - 1)]);
    }
    Some(out)
}

pub fn decode(handle: &str) -> Option<u64> {
    let mut mixed = 0u64;
    let mut count = 0;
    let mut rest = handle;
    while !rest.is_empty() {
        let end = rest[1..].find(|c: char| c.is_ascii_uppercase()).map_or(rest.len(), |i| i + 1);
        let index = WORDS.binary_search(&&rest[..end]).ok()?;
        mixed = (mixed << WORD_BITS) | index as u64;
        count += 1;
        if count > 4 {
            return None;
        }
        rest = &rest[end..];
    }
    match count {
        3 => Some(SHORT.times(mixed, SHORT.back)),
        4 => Some(LONG.times(mixed, LONG.back)).filter(|n| n >> SHORT.bits != 0),
        _ => None,
    }
}

/// True for text that can only be meant as a handle: capitalised ASCII letters.
/// Channel names have no capitals and IDs have no lower case.
pub fn looks_like_handle(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_uppercase())
        && text.bytes().all(|b| b.is_ascii_alphabetic())
        && text.bytes().any(|b| b.is_ascii_lowercase())
}

pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, b| (hash ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// What a handle stands for: one message, with the content one user saw.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Record {
    pub team: String,
    pub user: String,
    pub channel: String,
    pub ts: String,
    /// The parent, when the message is a reply.
    pub thread: Option<String>,
    pub fingerprint: u64,
}

impl Record {
    fn line(&self, number: u64) -> String {
        let body = format!(
            "{number}\t{}\t{}\t{}\t{}\t{}\t{:016x}",
            self.team,
            self.user,
            self.channel,
            self.ts,
            self.thread.as_deref().unwrap_or("-"),
            self.fingerprint
        );
        format!("{body}\t{:08x}\n", check(&body))
    }

    fn parse(line: &str) -> Option<(u64, Record)> {
        let (body, sum) = line.rsplit_once('\t')?;
        if sum.len() != 8 || u32::from_str_radix(sum, 16).ok()? != check(body) {
            return None;
        }
        let mut f = body.split('\t');
        let mut next = || f.next();
        let number = next()?.parse().ok()?;
        let record = Record {
            team: next()?.into(),
            user: next()?.into(),
            channel: next()?.into(),
            ts: next()?.into(),
            thread: Some(next()?).filter(|t| *t != "-").map(Into::into),
            fingerprint: u64::from_str_radix(next()?, 16).ok()?,
        };
        Some((number, record))
    }
}

fn check(body: &str) -> u32 {
    (fnv1a(body.as_bytes()) >> 32) as u32
}

/// Complete, undamaged lines. A last line without a newline is still being written.
fn records(text: &str) -> impl DoubleEndedIterator<Item = (u64, Record)> {
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    whole.split('\n').filter_map(Record::parse)
}

pub trait Clock {
    fn now(&self) -> SystemTime;
    fn sleep(&self, time: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

fn ticks(time: SystemTime) -> u64 {
    let since = time.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    (since.saturating_sub(EPOCH).as_millis() / TICK_MS) as u64
}

pub struct Handles<'a> {
    pub store: &'a Store,
    pub clock: &'a dyn Clock,
}

/// One entry per record. `None` means "show the full form instead", and then
/// `problem` says why.
#[derive(Debug, Default)]
pub struct Issued {
    pub numbers: Vec<Option<u64>>,
    pub problem: Option<String>,
}

impl Handles<'_> {
    /// `Ok(None)` when the number is not in the table.
    pub fn find(&self, number: u64) -> Result<Option<Record>> {
        let text = self.store.read(FILE)?;
        let mut found: Option<Record> = None;
        for (_, record) in records(&text).filter(|(n, _)| *n == number) {
            // Cannot happen while the invariant holds. If it does, do not guess.
            if found.as_ref().is_some_and(|f| *f != record) {
                return Ok(None);
            }
            found = Some(record);
        }
        Ok(found)
    }

    /// Gives every record a number, reusing the ones that were shown before.
    /// Failing to do so never fails the command that displays the messages.
    pub fn issue(&self, wanted: &[Record], deadline: Instant) -> Issued {
        let mut known = HashMap::new();
        if let Ok(text) = self.store.read(FILE) {
            lookup(&text, wanted, &mut known);
        }
        let mut problem = None;
        if wanted.iter().any(|r| !known.contains_key(r)) {
            match self.add(wanted, &mut known, deadline) {
                Ok(()) => {}
                Err(reason) => problem = Some(reason),
            }
        }
        Issued { numbers: wanted.iter().map(|r| known.get(r).copied()).collect(), problem }
    }

    fn add(
        &self,
        wanted: &[Record],
        known: &mut HashMap<Record, u64>,
        deadline: Instant,
    ) -> std::result::Result<(), String> {
        let say = |e: crate::error::Error| e.message().to_string();
        let touched = self.store.modified();
        let lock = self.store.lock(deadline).map_err(say)?;
        let start = ticks(self.clock.now());

        let (mut file, mut text) = self.store.open_append(FILE).map_err(say)?;
        if text.len() > MAX_BYTES {
            let from = text.len() / 2;
            let cut = text.as_bytes()[from..].iter().position(|b| *b == b'\n');
            let kept = cut.map_or("", |i| &text[from + i + 1..]);
            self.store.replace(FILE, kept).map_err(say)?;
            (file, text) = self.store.open_append(FILE).map_err(say)?;
        }
        let torn = !text.is_empty() && !text.ends_with('\n');
        if torn {
            text.push('\n');
        }
        // Another process may have added some of them in the meantime.
        lookup(&text, wanted, known);
        let mut missing: Vec<&Record> = Vec::new();
        for record in wanted {
            if !known.contains_key(record) && !missing.contains(&record) {
                missing.push(record);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        let last = records(&text).next_back().map(|(n, _)| n);
        let latest = last.or_else(|| touched.map(ticks)).unwrap_or(0);
        if latest > start + AHEAD {
            return Err("the clock went back, so messages have no short handles for now".into());
        }
        let first = last.unwrap_or(0).max(start) + 1;
        let end = first + missing.len() as u64 - 1;
        let mut lines = String::from(if torn { "\n" } else { "" });
        for (number, record) in (first..).zip(&missing) {
            lines.push_str(&record.line(number));
        }

        // Wait until the clock has passed the last number, still holding the lock.
        let patience = Duration::from_millis((end - start) * TICK_MS as u64 + 1000);
        let give_up = deadline.min(Instant::now() + patience);
        loop {
            let now = ticks(self.clock.now());
            if Instant::now() >= give_up {
                return Err("no time left to make short handles".into());
            }
            if now > end {
                break;
            }
            let wait = Duration::from_millis((end + 1 - now) * TICK_MS as u64);
            self.clock.sleep(wait.min(give_up.saturating_duration_since(Instant::now())));
        }
        file.write_all(lines.as_bytes()).map_err(|e| format!("cannot save handles: {e}"))?;
        // Must come after the wait: if the lock is still this file now, any other
        // lock was taken after the clock had passed `end`.
        if !lock.still_current() {
            return Err("~/.config/slka was replaced while saving handles".into());
        }
        known.extend(missing.into_iter().cloned().zip(first..));
        Ok(())
    }
}

/// Adds the newest number of every wanted record found in the table.
fn lookup(text: &str, wanted: &[Record], known: &mut HashMap<Record, u64>) {
    let by_ts: HashMap<&str, ()> = wanted.iter().map(|r| (r.ts.as_str(), ())).collect();
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    for line in whole.split('\n') {
        if line.split('\t').nth(4).is_some_and(|ts| by_ts.contains_key(ts))
            && let Some((number, record)) = Record::parse(line)
            && wanted.contains(&record)
        {
            known.insert(record, number);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{Home, soon};
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A clock that only moves when told to, or when someone sleeps.
    struct Fake<'a> {
        now: Cell<SystemTime>,
        on_sleep: RefCell<Option<Box<dyn FnOnce() + 'a>>>,
    }

    impl<'a> Fake<'a> {
        fn new() -> Self {
            // Real file times must not look like they are in the future.
            let now = SystemTime::now() + Duration::from_secs(3600);
            Fake { now: Cell::new(now), on_sleep: RefCell::new(None) }
        }
        fn advance(&self, ms: u64) {
            self.now.set(self.now.get() + Duration::from_millis(ms));
        }
        fn back(&self, ms: u64) {
            self.now.set(self.now.get() - Duration::from_millis(ms));
        }
    }

    impl Clock for Fake<'_> {
        fn now(&self) -> SystemTime {
            self.now.get()
        }
        fn sleep(&self, time: Duration) {
            if let Some(hook) = self.on_sleep.borrow_mut().take() {
                hook();
            }
            self.now.set(self.now.get() + time);
        }
    }

    fn record(n: u64) -> Record {
        Record {
            team: "T1".into(),
            user: "U1".into(),
            channel: "C1".into(),
            ts: format!("{n}.000100"),
            thread: n.is_multiple_of(3).then(|| "1.000000".into()),
            fingerprint: n * 7,
        }
    }

    /// Changes the table behind the program's back, keeping it private.
    fn tamper(store: &Store, bytes: &[u8]) {
        let path = store.path(FILE);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// Small deterministic generator, so failures can be repeated.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    #[test]
    fn words_are_usable() {
        assert_eq!(WORDS.len(), 1 << WORD_BITS);
        assert!(WORDS.is_sorted_by(|a, b| a < b));
        for word in WORDS.iter() {
            assert!((4..=8).contains(&word.len()), "{word}");
            assert!(word.starts_with(|c: char| c.is_ascii_uppercase()), "{word}");
            assert!(word[1..].bytes().all(|b| b.is_ascii_lowercase()), "{word}");
        }
    }

    #[test]
    fn released_constants_do_not_change() {
        assert_eq!(fnv1a(include_bytes!("words.txt")), 13_708_710_839_444_508_825);
        assert_eq!(encode(0).unwrap(), "AbilityAbilityAbility");
        assert_eq!(encode(123_456_789).unwrap(), "SectorRuleUnion");
        assert_eq!(encode(1 << 33).unwrap(), "WritesAbilityAbilityAbility");
    }

    #[test]
    fn numbers_survive_a_round_trip() {
        let mut rng = Rng(42);
        let edge = 1u64 << 33;
        let mut numbers: Vec<u64> = vec![0, 1, edge - 1, edge, edge + 1, (1 << 44) - 1];
        numbers.extend((0..20_000).map(|_| rng.below(1 << 44)));
        numbers.extend(5_000_000..5_020_000);
        numbers.extend((0..20_000).map(|_| rng.below(edge)));
        let distinct: HashSet<u64> = numbers.iter().copied().collect();
        let handles: HashSet<String> = distinct.iter().map(|n| encode(*n).unwrap()).collect();
        assert_eq!(handles.len(), distinct.len());
        for n in numbers {
            let handle = encode(n).unwrap();
            assert!(looks_like_handle(&handle));
            assert_eq!(decode(&handle), Some(n), "{handle}");
        }
        assert_eq!(encode(1 << 44), None);
    }

    #[test]
    fn rejects_what_is_not_a_handle() {
        let h = encode(1234).unwrap();
        for bad in ["", "River", "RiverStone", "riverStoneCloud", "RiverStoneClou", "RiverStone日本"] {
            assert_eq!(decode(bad), None, "{bad}");
        }
        assert_eq!(decode(&format!("{h}{h}")), None);
        // A short number must not have a second, longer spelling.
        let padded = LONG.times(1234, LONG.by);
        let long: String = [33, 22, 11, 0].map(|s| WORDS[(padded >> s) as usize & 2047]).concat();
        assert_eq!(decode(&long), None);
        assert!(!looks_like_handle("general") && !looks_like_handle("C0ABC123") && !looks_like_handle("ABC"));
    }

    #[test]
    fn same_content_keeps_its_handle_and_new_content_gets_another() {
        let home = Home::new();
        let store = home.store();
        let clock = Fake::new();
        let handles = Handles { store: &store, clock: &clock };
        let first = handles.issue(&[record(1), record(2), record(1)], soon());
        assert_eq!(first.problem, None);
        assert_eq!(first.numbers[0], first.numbers[2]);
        assert_eq!(
            handles.issue(&[record(2), record(1)], soon()).numbers,
            [first.numbers[1], first.numbers[0]]
        );
        let mut edited = record(1);
        edited.fingerprint += 1;
        let after = handles.issue(std::slice::from_ref(&edited), soon());
        assert_ne!(after.numbers[0], first.numbers[0]);
        assert_eq!(handles.find(first.numbers[0].unwrap()).unwrap(), Some(record(1)));
        assert_eq!(handles.find(after.numbers[0].unwrap()).unwrap(), Some(edited));
        assert_eq!(handles.find(99).unwrap(), None);
    }

    /// Issue, compact, lose, damage, restore and use handles in random order. An
    /// old handle must name its own message or nothing.
    #[test]
    fn an_old_handle_never_names_another_message() {
        for seed in 1..=60 {
            let mut rng = Rng(seed * 0x9e37_79b9);
            let home = Home::new();
            let mut store = home.store();
            let clock = Fake::new();
            let mut shown: HashMap<u64, Record> = HashMap::new();
            let mut backup: Option<Vec<u8>> = None;
            let mut next = 0;
            for _ in 0..300 {
                let file = store.path(FILE);
                match rng.below(12) {
                    0 => backup = fs::read(&file).ok(),
                    1 => {
                        if let Some(old) = &backup {
                            tamper(&store, old);
                        }
                    }
                    2 => drop(fs::remove_file(&file)),
                    3 => {
                        fs::remove_dir_all(home.0.join(".config")).unwrap();
                        store = home.store();
                    }
                    4 => {
                        if let Ok(mut bytes) = fs::read(&file)
                            && !bytes.is_empty()
                        {
                            let at = rng.below(bytes.len() as u64) as usize;
                            bytes[at] = rng.below(256) as u8;
                            tamper(&store, &bytes);
                        }
                    }
                    5 => {
                        if let Ok(bytes) = fs::read(&file) {
                            let keep = rng.below(bytes.len() as u64 + 1) as usize;
                            tamper(&store, &bytes[..keep]);
                        }
                    }
                    6 => {
                        // Half of the table is dropped, as compaction does.
                        if let Ok(text) = fs::read_to_string(&file) {
                            let half = text.len() / 2;
                            let cut = text[half..].find('\n').map_or(text.len(), |i| half + i + 1);
                            tamper(&store, &text.as_bytes()[cut..]);
                        }
                    }
                    7 => clock.advance(rng.below(20)),
                    _ => {
                        let count = rng.below(30) + 1;
                        let wanted: Vec<Record> = (0..count)
                            .map(|_| {
                                next += 1;
                                record(if rng.below(4) == 0 { rng.below(next) } else { next })
                            })
                            .collect();
                        let issued = Handles { store: &store, clock: &clock }.issue(&wanted, soon());
                        assert_eq!(issued.problem, None, "seed {seed}");
                        for (n, r) in issued.numbers.iter().zip(&wanted) {
                            let old = shown.insert(n.unwrap(), r.clone());
                            assert!(old.is_none_or(|o| o == *r), "seed {seed}: {n:?} was reused");
                        }
                    }
                }
                let handles = Handles { store: &store, clock: &clock };
                for (n, r) in shown.iter().take(5) {
                    let found = handles.find(*n).unwrap();
                    assert!(found.is_none() || found.as_ref() == Some(r), "seed {seed}");
                }
            }
        }
    }

    /// F-01: the directory disappears while one process waits, and another
    /// process issues numbers under a new lock.
    #[test]
    fn replacing_the_directory_while_waiting_is_safe() {
        let home = Home::new();
        let store = home.store();
        let other: RefCell<Vec<u64>> = RefCell::new(Vec::new());
        let other_clock = Fake::new();
        let clock = Fake::new();
        other_clock.now.set(clock.now.get() + Duration::from_millis(20));
        *clock.on_sleep.borrow_mut() = Some(Box::new(|| {
            fs::remove_dir_all(home.0.join(".config")).unwrap();
            let store = home.store();
            let issued = Handles { store: &store, clock: &other_clock }.issue(&[record(500)], soon());
            other.borrow_mut().extend(issued.numbers.iter().map(|n| n.unwrap()));
        }));
        let wanted: Vec<Record> = (1..=200).map(record).collect();
        let issued = Handles { store: &store, clock: &clock }.issue(&wanted, soon());
        assert!(issued.problem.is_some());
        assert!(issued.numbers.iter().all(Option::is_none));
        let b = other.borrow()[0];
        let handles = Handles { store: &store, clock: &clock };
        assert_eq!(handles.find(b).unwrap(), Some(record(500)));
    }

    #[test]
    fn a_clock_that_went_back_stops_new_handles() {
        let home = Home::new();
        let store = home.store();
        let clock = Fake::new();
        let handles = Handles { store: &store, clock: &clock };
        let first = handles.issue(&[record(1)], soon()).numbers[0].unwrap();
        clock.back(500);
        let second = handles.issue(&[record(2)], soon()).numbers[0].unwrap();
        assert!(second > first);
        clock.back(60_000);
        let third = handles.issue(&[record(3), record(1)], soon());
        assert_eq!(third.numbers, [None, Some(first)]);
        assert!(third.problem.unwrap().contains("clock"));
        // A new table falls back to the time the directory last changed.
        fs::remove_file(store.path(FILE)).unwrap();
        clock.back(7_200_000);
        assert_eq!(handles.issue(&[record(4)], soon()).numbers, [None]);
    }

    #[test]
    fn compaction_keeps_the_newest_records() {
        let home = Home::new();
        let store = home.store();
        let clock = Fake::new();
        let handles = Handles { store: &store, clock: &clock };
        let old = handles.issue(&[record(1)], soon()).numbers[0].unwrap();
        let mut text = fs::read_to_string(store.path(FILE)).unwrap();
        let mut n = old;
        while text.len() <= MAX_BYTES {
            n += 1;
            text.push_str(&record(n).line(n));
        }
        fs::write(store.path(FILE), &text).unwrap();
        clock.advance(n * 5);
        let new = handles.issue(&[record(1_000_000_000)], soon());
        assert_eq!(new.problem, None);
        assert!(new.numbers[0].unwrap() > n);
        assert!(fs::metadata(store.path(FILE)).unwrap().len() < (MAX_BYTES / 2 + 200) as u64);
        assert_eq!(handles.find(old).unwrap(), None);
        assert_eq!(handles.find(n).unwrap(), Some(record(n)));
    }

    #[test]
    fn a_torn_last_line_is_ignored_and_then_closed() {
        let home = Home::new();
        let store = home.store();
        let clock = Fake::new();
        let handles = Handles { store: &store, clock: &clock };
        let a = handles.issue(&[record(1)], soon()).numbers[0].unwrap();
        let text = fs::read_to_string(store.path(FILE)).unwrap();
        fs::write(store.path(FILE), format!("{text}{}", &record(2).line(a + 1)[..30])).unwrap();
        assert_eq!(handles.find(a + 1).unwrap(), None);
        let b = handles.issue(&[record(3)], soon()).numbers[0].unwrap();
        assert_eq!(handles.find(a).unwrap(), Some(record(1)));
        assert_eq!(handles.find(b).unwrap(), Some(record(3)));
    }
}
