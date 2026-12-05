//! Argument parsing (docs/DESIGN.md 5.2). Message text often starts with `-`, so
//! only `-x...` and `--x...` (a letter right after the dashes) count as options,
//! and an unknown one is an error instead of becoming text.

use crate::download::{DEFAULT_MAX, MAX};
use crate::error::{Error, Result};

#[derive(Debug, Default, PartialEq)]
pub struct Global {
    pub workspace: Option<String>,
    pub json: bool,
}

/// Text given as an argument, or `-` for standard input.
#[derive(Debug, PartialEq)]
pub enum Text {
    Literal(String),
    Stdin,
}

#[derive(Debug, PartialEq)]
pub enum Change {
    All(Text),
    Sub(String, String),
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Help(Option<String>),
    Version,
    Read { targets: Vec<String>, n: usize, before: Option<String>, after: Option<String>, full: bool },
    Search { query: String, n: usize, page: usize, context: usize },
    Post { target: String, text: Text },
    Edit { target: String, change: Change },
    Delete { targets: Vec<String> },
    React { target: String, emoji: String, remove: bool },
    Download { targets: Vec<String>, dir: Option<String>, max: u64 },
    Find { text: String },
    Api { method: String, params: Vec<(String, String)>, body: Option<Text> },
    Auth { check: bool, remove: bool, open: bool },
}

pub const COMMANDS: [&str; 11] =
    ["read", "search", "post", "edit", "delete", "react", "download", "find", "api", "auth", "help"];

/// Option name and how many values follow it.
fn options(command: &str) -> &'static [(&'static str, usize)] {
    match command {
        "read" => &[("-n", 1), ("--before", 1), ("--after", 1), ("--full", 0)],
        "search" => &[("-n", 1), ("-p", 1), ("-C", 1)],
        "edit" => &[("--sub", 2)],
        "react" => &[("--remove", 0)],
        "download" => &[("-o", 1), ("--max", 1)],
        "api" => &[("--body", 1)],
        "auth" => &[("--check", 0), ("--remove", 0), ("--open", 0)],
        _ => &[],
    }
}

const GLOBALS: [(&str, usize); 4] = [("-w", 1), ("--json", 0), ("-h", 0), ("--help", 0)];

struct Word {
    text: String,
    literal: bool,
}

struct Parsed {
    words: Vec<Word>,
    options: Vec<(&'static str, Vec<String>)>,
}

impl Parsed {
    fn flag(&self, name: &str) -> bool {
        self.options.iter().any(|(n, _)| *n == name)
    }

    fn value(&mut self, name: &str) -> Option<String> {
        self.options.iter_mut().find(|(n, _)| *n == name).and_then(|(_, v)| v.pop())
    }

    fn number(&mut self, name: &str, default: usize, max: usize) -> Result<usize> {
        let Some(value) = self.value(name) else { return Ok(default) };
        match value.parse() {
            Ok(n) if (1..=max).contains(&n) => Ok(n),
            _ => Err(Error::Usage(format!("{name} takes a number from 1 to {max}"))),
        }
    }
}

fn looks_like_option(arg: &str) -> bool {
    let rest = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
    rest.is_some_and(|r| r.starts_with(|c: char| c.is_ascii_alphabetic()))
}

fn lex(command: &str, args: &[String]) -> Result<Parsed> {
    let known = |name: &str| options(command).iter().chain(&GLOBALS).find(|(n, _)| *n == name).copied();
    let mut parsed = Parsed { words: Vec::new(), options: Vec::new() };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            parsed.words.extend(args.map(|a| Word { text: a.clone(), literal: true }));
            break;
        }
        if !looks_like_option(arg) {
            parsed.words.push(Word { text: arg.clone(), literal: false });
            continue;
        }
        // `--before=2h` and `-n5` are accepted for options that take one value.
        let joined = match arg.split_once('=') {
            Some((name, value)) if arg.starts_with("--") => Some((name, value)),
            _ if !arg.starts_with("--") && arg.len() > 2 && arg[2..].bytes().all(|b| b.is_ascii_digit()) => {
                Some(arg.split_at(2))
            }
            _ => None,
        };
        let (name, mut values) = match joined {
            Some((name, value)) if known(name).is_some_and(|(_, count)| count == 1) => {
                (name, vec![value.to_string()])
            }
            _ => (arg.as_str(), Vec::new()),
        };
        let Some((name, count)) = known(name) else {
            // Slack excludes words and modifiers with a dash: `-from:me`.
            if command == "search" && !arg.starts_with("--") {
                parsed.words.push(Word { text: arg.clone(), literal: false });
                continue;
            }
            let shown: String = arg.chars().take(40).collect();
            return Err(Error::Usage(format!("unknown option {shown}. If it is text, put -- before it")));
        };
        // A repeated switch means the same; with a value, one of the two is a mistake.
        if count > 0 && parsed.flag(name) {
            return Err(Error::Usage(format!("{name} was given twice")));
        }
        while values.len() < count {
            let Some(value) = args.next() else {
                let values = if count == 1 { "a value" } else { "OLD and NEW" };
                return Err(Error::Usage(format!("{name} needs {values}")));
            };
            values.push(value.clone());
        }
        parsed.options.push((name, values));
    }
    Ok(parsed)
}

/// `500MB`, `2GB`, `800KB` or bytes, counted by thousands like the output.
fn bytes(text: &str) -> Result<u64> {
    let upper = text.to_ascii_uppercase();
    let (digits, unit) = upper.split_at(upper.find(|c: char| !c.is_ascii_digit()).unwrap_or(upper.len()));
    let unit = match unit {
        "" | "B" => 1,
        "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        _ => 0,
    };
    match digits.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)) {
        Some(n) if (1..=MAX).contains(&n) => Ok(n),
        _ => Err(Error::Usage("--max takes a size such as 500MB or 2GB, at most 4GB".into())),
    }
}

fn text(word: Word) -> Result<Text> {
    match (word.text.as_str(), word.literal) {
        ("-", false) => Ok(Text::Stdin),
        (t, _) if t.trim().is_empty() => Err(Error::Usage("TEXT is empty".into())),
        _ => Ok(Text::Literal(word.text)),
    }
}

/// Splits off the command name, which may come after global options.
fn split_command(args: &[String]) -> Result<(String, Vec<String>)> {
    let mut rest = args.to_vec();
    let mut i = 0;
    while i < rest.len() && looks_like_option(&rest[i]) {
        match rest[i].as_str() {
            "-h" | "--help" => return Ok(("help".into(), Vec::new())),
            "--version" | "-V" => return Ok(("--version".into(), Vec::new())),
            "-w" => i += 2,
            _ => i += 1,
        }
    }
    if i >= rest.len() {
        return Ok(("help".into(), rest));
    }
    let command = rest.remove(i);
    Ok((command, rest))
}

pub fn parse(args: &[String]) -> Result<(Global, Command)> {
    let (name, rest) = split_command(args)?;
    if name == "--version" {
        return Ok((Global::default(), Command::Version));
    }
    if !COMMANDS.contains(&name.as_str()) {
        let shown: String = name.chars().take(40).collect();
        return Err(Error::Usage(format!("unknown command {shown}. Commands: {}", COMMANDS.join(" "))));
    }
    let mut p = lex(&name, &rest)?;
    if p.flag("-h") || p.flag("--help") {
        return Ok((Global::default(), Command::Help(Some(name))));
    }
    let global = Global { workspace: p.value("-w"), json: p.flag("--json") };
    let mut words = std::mem::take(&mut p.words);
    let strings = |words: Vec<Word>| words.into_iter().map(|w| w.text).collect::<Vec<_>>();
    let exactly = |words: &[Word], count: usize, usage: &str| match words.len() {
        n if n == count => Ok(()),
        n if n > count => Err(Error::Usage(format!("too many arguments; quote TEXT. {usage}"))),
        _ => Err(Error::Usage(usage.to_string())),
    };
    let command = match name.as_str() {
        "read" => {
            if words.is_empty() {
                return Err(Error::Usage(
                    "read TARGET... [-n 20] [--before X] [--after X] [--full]. \
                     Write a channel as general, not #general"
                        .into(),
                ));
            }
            Command::Read {
                n: p.number("-n", 20, 200)?,
                before: p.value("--before"),
                after: p.value("--after"),
                full: p.flag("--full"),
                targets: strings(words),
            }
        }
        "search" => {
            let query = strings(words).join(" ");
            if query.trim().is_empty() {
                return Err(Error::Usage("search WORDS... [-n 10] [-p PAGE] [-C N]".into()));
            }
            Command::Search {
                query,
                n: p.number("-n", 10, 100)?,
                page: p.number("-p", 1, 100)?,
                context: p.number("-C", 0, 10)?,
            }
        }
        "post" => {
            exactly(&words, 2, "post TARGET TEXT")?;
            let body = text(words.remove(1))?;
            Command::Post { target: words.remove(0).text, text: body }
        }
        "edit" => {
            let sub = p.options.iter_mut().find(|(n, _)| *n == "--sub").map(|(_, v)| v);
            let change = if let Some(values) = sub {
                exactly(&words, 1, "edit MSG --sub OLD NEW (no TEXT with --sub)")?;
                let new = values.pop().unwrap_or_default();
                let old = values.pop().unwrap_or_default();
                if old.is_empty() {
                    return Err(Error::Usage("OLD is empty".into()));
                }
                Change::Sub(old, new)
            } else {
                exactly(&words, 2, "edit MSG TEXT | edit MSG --sub OLD NEW")?;
                Change::All(text(words.remove(1))?)
            };
            Command::Edit { target: words.remove(0).text, change }
        }
        "delete" => {
            if words.is_empty() {
                return Err(Error::Usage("delete MSG...".into()));
            }
            Command::Delete { targets: strings(words) }
        }
        "react" => {
            exactly(&words, 2, "react MSG EMOJI [--remove]")?;
            let emoji = words.remove(1).text;
            let emoji = emoji.trim_matches(':').to_string();
            if emoji.is_empty() || !emoji.is_ascii() || emoji.contains(char::is_whitespace) {
                return Err(Error::Usage("EMOJI is a name such as +1 or white_check_mark".into()));
            }
            Command::React { target: words.remove(0).text, emoji, remove: p.flag("--remove") }
        }
        "download" => {
            if words.is_empty() {
                return Err(Error::Usage("download FILE|MSG... [-o DIR] [--max 100MB]".into()));
            }
            let max = p.value("--max").map_or(Ok(DEFAULT_MAX), |v| bytes(&v))?;
            Command::Download { dir: p.value("-o"), max, targets: strings(words) }
        }
        "find" => {
            let text = strings(words).join(" ");
            if text.trim().is_empty() {
                return Err(Error::Usage("find TEXT".into()));
            }
            Command::Find { text }
        }
        "api" => {
            if words.is_empty() {
                return Err(Error::Usage("api METHOD [k=v...] [--body JSON]".into()));
            }
            let method = words.remove(0).text;
            let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'_';
            if method.is_empty() || !method.bytes().all(valid) {
                return Err(Error::Usage("METHOD is a name such as conversations.info".into()));
            }
            let mut params = Vec::new();
            for word in words {
                match word.text.split_once('=') {
                    Some((k, v)) if !k.is_empty() => params.push((k.to_string(), v.to_string())),
                    _ => return Err(Error::Usage("parameters are written k=v".into())),
                }
            }
            if params.iter().any(|(k, _)| k == "token") {
                return Err(Error::Usage("do not pass a token; run: slka auth".into()));
            }
            let body = p.value("--body").map(|b| if b == "-" { Text::Stdin } else { Text::Literal(b) });
            if body.is_some() && !params.is_empty() {
                return Err(Error::Usage("use either k=v or --body, not both".into()));
            }
            Command::Api { method, params, body }
        }
        "auth" => {
            if !words.is_empty() {
                return Err(Error::Usage(
                    "auth takes no token argument: it would stay in shell history. \
                     Run slka auth and paste, or pipe it in. If you typed a real token, revoke it"
                        .into(),
                ));
            }
            let (check, remove) = (p.flag("--check"), p.flag("--remove"));
            if check && remove {
                return Err(Error::Usage("use either --check or --remove".into()));
            }
            Command::Auth { check, remove, open: p.flag("--open") }
        }
        _ => Command::Help(strings(words).into_iter().next()),
    };
    Ok((global, command))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<(Global, Command)> {
        parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    fn command(args: &[&str]) -> Command {
        run(args).unwrap().1
    }

    fn usage(args: &[&str]) -> String {
        match run(args) {
            Err(Error::Usage(m)) => m,
            other => panic!("expected a usage error for {args:?}, got {other:?}"),
        }
    }

    fn literal(s: &str) -> Text {
        Text::Literal(s.into())
    }

    #[test]
    fn text_may_start_with_a_dash() {
        for body in ["- 項目", "-5 度", "---", "-", "--", "- [ ] a"] {
            if body == "-" {
                assert_eq!(
                    command(&["post", "general", body]),
                    Command::Post { target: "general".into(), text: Text::Stdin }
                );
            } else if body != "--" {
                assert_eq!(
                    command(&["post", "general", body]),
                    Command::Post { target: "general".into(), text: literal(body) }
                );
            }
        }
        assert_eq!(
            command(&["post", "general", "--", "--sub=a b"]),
            Command::Post { target: "general".into(), text: literal("--sub=a b") }
        );
        assert_eq!(
            command(&["post", "general", "--", "-"]),
            Command::Post { target: "general".into(), text: literal("-") }
        );
    }

    #[test]
    fn a_mistyped_option_never_becomes_text() {
        for body in ["--sbu", "--sub=旧,新", "--sub=10 時,11 時", "-sub a", "--x", "-x"] {
            assert!(usage(&["edit", "H", body]).contains("put -- before it"), "{body}");
        }
        usage(&["edit", "H", "--sbu", "a", "b"]);
        usage(&["edit", "H", "--sub", "a"]);
        usage(&["edit", "H", "--sub", "", "b"]);
        usage(&["edit", "H", "text", "--sub", "a", "b"]);
        usage(&["edit", "H", "--sub", "a", "b", "--sub", "c", "d"]);
        usage(&["post", "general", "two", "words"]);
        usage(&["post", "general", "  "]);
        usage(&["post", "general"]);
    }

    #[test]
    fn substitution_takes_both_values_verbatim() {
        assert_eq!(
            command(&["edit", "H", "--sub", "--old", "-"]),
            Command::Edit { target: "H".into(), change: Change::Sub("--old".into(), "-".into()) }
        );
        assert_eq!(
            command(&["edit", "--sub", "a", "", "H"]),
            Command::Edit { target: "H".into(), change: Change::Sub("a".into(), String::new()) }
        );
    }

    #[test]
    fn options_and_globals() {
        let expected = Command::Read {
            targets: vec!["general".into()],
            n: 5,
            before: Some("2h".into()),
            after: None,
            full: true,
        };
        for args in [
            &["read", "general", "-n", "5", "--before", "2h", "--full"][..],
            &["read", "-n5", "--full", "--before=2h", "general"][..],
        ] {
            assert_eq!(command(args), expected);
        }
        let (global, _) = run(&["-w", "acme", "--json", "read", "general"]).unwrap();
        assert_eq!(global, Global { workspace: Some("acme".into()), json: true });
        let (global, _) = run(&["read", "general", "--json", "-w", "acme"]).unwrap();
        assert_eq!(global, Global { workspace: Some("acme".into()), json: true });
        for bad in ["0", "201", "x", "-1"] {
            usage(&["read", "general", "-n", bad]);
        }
        usage(&["read", "general", "-n", "5", "-n", "6"]);
        usage(&["read"]);
        assert!(usage(&["reply", "x"]).contains("Commands: read"));
    }

    #[test]
    fn help_and_version() {
        for args in [&[][..], &["help"], &["-h"], &["--help"]] {
            assert_eq!(command(args), Command::Help(None), "{args:?}");
        }
        assert_eq!(command(&["help", "post"]), Command::Help(Some("post".into())));
        assert_eq!(command(&["post", "--help"]), Command::Help(Some("post".into())));
        assert_eq!(command(&["--version"]), Command::Version);
        usage(&["delete", "H", "--version"]);
    }

    #[test]
    fn other_commands() {
        assert_eq!(
            command(&["search", "in:general", "デプロイ", "-C", "2"]),
            Command::Search { query: "in:general デプロイ".into(), n: 10, page: 1, context: 2 }
        );
        assert_eq!(
            command(&["search", "x", "-from:me"]),
            Command::Search { query: "x -from:me".into(), n: 10, page: 1, context: 0 }
        );
        assert_eq!(
            command(&["react", "H", ":+1:", "--remove"]),
            Command::React { target: "H".into(), emoji: "+1".into(), remove: true }
        );
        assert_eq!(
            command(&["react", "H", "-1"]),
            Command::React { target: "H".into(), emoji: "-1".into(), remove: false }
        );
        usage(&["react", "H", "👍"]);
        assert_eq!(
            command(&["api", "a.b", "k=v=w"]),
            Command::Api { method: "a.b".into(), params: vec![("k".into(), "v=w".into())], body: None }
        );
        for bad in ["https://evil.example/", "a/b", "../x", ""] {
            usage(&["api", bad]);
        }
        usage(&["api", "a.b", "k=v", "--body", "{}"]);
        usage(&["api", "a.b", "token=x"]);
        assert!(!usage(&["auth", "xoxp-1-2"]).contains("xoxp-1-2"));
    }
}
