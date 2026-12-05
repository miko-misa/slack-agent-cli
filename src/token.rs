//! The Slack token: checking, masking and storing it (docs/DESIGN.md chapter 4).

use std::fmt;
use std::time::Instant;

use crate::error::{Error, Result};
use crate::store::Store;

const FILE: &str = "tokens";

/// Only `slack.rs` looks inside. There is no `Display`.
#[derive(Clone)]
pub struct SecretToken(String);

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[masked]")
    }
}

impl SecretToken {
    /// Accepts only an official user token without rotation.
    pub fn parse(input: &str) -> Result<SecretToken> {
        let t = input.trim();
        let refuse = |m: &str| Err(Error::Auth(m.to_string()));
        if t.starts_with("xoxe.") || t.starts_with("xoxe-") {
            return refuse(
                "this token expires after 12 hours because the app has token rotation on. \
                 Rotation cannot be turned off; create a new app with the link from: slka auth",
            );
        }
        if t.starts_with("xoxb-") {
            return refuse("this is a bot token. Copy the User OAuth Token (xoxp-...) instead");
        }
        if t.starts_with("xoxc-") || t.starts_with("xoxd-") {
            return refuse("session tokens are not supported. Use a User OAuth Token (xoxp-...)");
        }
        let body = t.strip_prefix("xoxp-").unwrap_or_default();
        if body.len() < 10 || !body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return refuse("that is not a User OAuth Token. It starts with xoxp-");
        }
        Ok(SecretToken(t.to_string()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Hides everything shaped like a Slack token. The replaced characters are never
/// quotes or backslashes, so masked JSON is still valid JSON.
pub fn mask(text: &str) -> String {
    let secret = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'%');
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while let Some(at) = text[i..].find("xox").into_iter().chain(text[i..].find("xapp-")).min() {
        let start = i + at;
        let prefix = match &bytes[start..] {
            [b'x', b'o', b'x', kind, b'-' | b'.', ..] if kind.is_ascii_alphabetic() => 5,
            [b'x', b'a', b'p', b'p', b'-', ..] => 5,
            _ => {
                i = start + 3;
                continue;
            }
        };
        let length = bytes[start + prefix..].iter().take_while(|b| secret(**b)).count();
        if length >= 6 {
            out.push_str(&text[copied..start]);
            out.push_str("[masked]");
            copied = start + prefix + length;
        }
        i = start + prefix + length;
    }
    out.push_str(&text[copied..]);
    out
}

/// Masks inside the strings of a JSON text, also when a token is written with
/// escapes. Everything else, such as long numbers, stays as it is.
pub fn mask_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut rest = json;
    while let Some(start) = rest.find('"') {
        let mut escaped = false;
        let end = rest[start + 1..].find(|c| {
            let end = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            end
        });
        let Some(end) = end.map(|e| start + e + 2) else { break };
        let literal = &rest[start..end];
        let text: String = serde_json::from_str(literal).unwrap_or_default();
        let masked = mask(&text);
        out.push_str(&rest[..start]);
        if masked == text {
            out.push_str(literal);
        } else {
            out.push_str(&serde_json::Value::from(masked).to_string());
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone)]
pub struct Workspace {
    pub team: String,
    /// The part before `.slack.com`.
    pub domain: String,
    pub user: String,
    pub token: SecretToken,
}

/// The first line is the default workspace.
pub fn load(store: &Store) -> Result<Vec<Workspace>> {
    let mut all = Vec::new();
    for line in store.read(FILE)?.lines() {
        let mut f = line.split('\t');
        let (Some(team), Some(domain), Some(user), Some(token)) = (f.next(), f.next(), f.next(), f.next())
        else {
            return Err(Error::Local("~/.config/slka (tokens): damaged; run: slka auth".into()));
        };
        all.push(Workspace {
            team: team.into(),
            domain: domain.into(),
            user: user.into(),
            token: SecretToken::parse(token)?,
        });
    }
    Ok(all)
}

fn save(store: &Store, all: &[Workspace]) -> Result<()> {
    let text: String =
        all.iter().map(|w| format!("{}\t{}\t{}\t{}\n", w.team, w.domain, w.user, w.token.expose())).collect();
    store.replace(FILE, &text)
}

/// Adds a workspace, or replaces the token of one that is already there.
/// Returns true when it is the default.
pub fn add(store: &Store, new: Workspace, deadline: Instant) -> Result<bool> {
    let _lock = store.lock(deadline)?;
    let mut all = load(store)?;
    let at = match all.iter().position(|w| w.team == new.team) {
        Some(i) => {
            all[i] = new;
            i
        }
        None => {
            all.push(new);
            all.len() - 1
        }
    };
    save(store, &all)?;
    Ok(at == 0)
}

pub fn remove(store: &Store, team: &str, deadline: Instant) -> Result<()> {
    let _lock = store.lock(deadline)?;
    let mut all = load(store)?;
    all.retain(|w| w.team != team);
    save(store, &all)
}

pub fn choose<'a>(all: &'a [Workspace], wanted: Option<&str>) -> Result<&'a Workspace> {
    let Some(wanted) = wanted else {
        return all.first().ok_or_else(|| Error::Auth("no token yet. Run: slka auth".into()));
    };
    let name = wanted.trim_end_matches(".slack.com");
    all.iter().find(|w| w.domain == name || w.team == name).ok_or_else(|| {
        let known: Vec<&str> = all.iter().map(|w| w.domain.as_str()).collect();
        let known = if known.is_empty() { "none".into() } else { known.join(", ") };
        Error::Auth(format!("no token for workspace {}. Registered: {known}", mask(wanted)))
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::tests::{Home, soon};

    /// Built at run time so that the secret scanner never sees a token here.
    pub fn fake(kind: &str, n: u32) -> String {
        format!("xox{kind}-{n}-{}", "1234567890abcdef")
    }

    #[test]
    fn accepts_only_plain_user_tokens() {
        assert!(SecretToken::parse(&format!(" {}\n", fake("p", 1))).is_ok());
        for kind in ["b", "c", "d", "e", "a"] {
            assert!(SecretToken::parse(&fake(kind, 1)).is_err(), "{kind}");
        }
        let rotating = format!("xoxe.{}", fake("p", 1));
        let (spaced, header) = (format!("{} x", fake("p", 1)), format!("{}\r\nX: y", fake("p", 1)));
        for bad in [rotating.as_str(), "", "hello", "xoxp-", "xoxp-short", spaced.as_str(), header.as_str()] {
            assert!(SecretToken::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(format!("{:?}", SecretToken::parse(&fake("p", 1)).unwrap()), "[masked]");
    }

    #[test]
    fn masks_every_shape() {
        for kind in ["p", "b", "c", "d", "e", "a", "s"] {
            assert_eq!(mask(&format!("a {} b", fake(kind, 1))), "a [masked] b");
        }
        assert_eq!(mask(&format!("{{\"t\":\"{}\"}}", fake("p", 1))), "{\"t\":\"[masked]\"}");
        assert_eq!(mask(&format!("xoxe.{}、次", fake("p", 1))), "[masked]、次");
        assert_eq!(mask(&format!("xapp-{}", "1-A0-123456")), "[masked]");
        assert_eq!(mask(&[fake("p", 1), fake("b", 2)].join(" ")), "[masked] [masked]");
        for plain in ["xox", "xoxp-...", "xoxp- and xoxb-", "xoxo 日本", "", "boxoxoxp"] {
            assert_eq!(mask(plain), plain);
        }
    }

    #[test]
    fn masks_escaped_tokens_in_json() {
        let token = fake("p", 1);
        let escaped = token.replacen('x', "\\u0078", 1);
        let json = format!(
            r#"{{"a":"{escaped}","b":"\"{token}","n":12345678901234567890123,"c":"\\","d":"\u00e9"}}"#
        );
        let masked = mask_json(&json);
        assert_eq!(
            masked,
            r#"{"a":"[masked]","b":"\"[masked]","n":12345678901234567890123,"c":"\\","d":"\u00e9"}"#
        );
        assert_eq!(mask_json("[1.10, null]"), "[1.10, null]");
    }

    #[test]
    fn stores_one_token_per_workspace() {
        let home = Home::new();
        let store = home.store();
        let ws = |team: &str, domain: &str, n| Workspace {
            team: team.into(),
            domain: domain.into(),
            user: "U1".into(),
            token: SecretToken::parse(&fake("p", n)).unwrap(),
        };
        assert!(choose(&load(&store).unwrap(), None).is_err());
        assert!(add(&store, ws("T1", "acme", 1), soon()).unwrap());
        assert!(!add(&store, ws("T2", "beta", 2), soon()).unwrap());
        assert!(add(&store, ws("T1", "acme", 3), soon()).unwrap());
        let all = load(&store).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(choose(&all, None).unwrap().token.expose(), fake("p", 3));
        assert_eq!(choose(&all, Some("beta")).unwrap().team, "T2");
        assert_eq!(choose(&all, Some("T2")).unwrap().team, "T2");
        assert!(choose(&all, Some("gamma")).is_err());
        remove(&store, "T1", soon()).unwrap();
        assert_eq!(load(&store).unwrap().len(), 1);
    }
}
