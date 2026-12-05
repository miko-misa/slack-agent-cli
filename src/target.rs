//! What the user typed as TARGET, MSG or X, before anything is looked up
//! (docs/DESIGN.md 5.2).

use jiff::{Timestamp, civil, tz::TimeZone};

use crate::error::{Error, Result};
use crate::handles;
use crate::names::{is_channel, is_file, is_user};
use crate::render::{clean_line, valid_ts};

/// One possible meaning of a name.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub kind: &'static str,
    pub id: String,
    pub name: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Spec {
    ChannelName(String),
    UserName(String),
    ChannelId(String),
    UserId(String),
    Handle(u64),
    Message { channel: String, ts: String, thread: Option<String> },
    File(String),
}

/// A spec, and the workspace a URL names.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub spec: Spec,
    pub domain: Option<String>,
}

fn bad(message: String) -> Error {
    Error::Target(message, Vec::new())
}

pub fn parse(text: &str) -> Result<Target> {
    let plain = |spec| Ok(Target { spec, domain: None });
    let text = text.trim();
    if text.starts_with("https://") {
        return parse_url(text);
    }
    if let Some(name) = text.strip_prefix('#').filter(|n| !n.is_empty()) {
        return plain(Spec::ChannelName(name.to_string()));
    }
    if let Some(name) = text.strip_prefix('@').filter(|n| !n.is_empty()) {
        return plain(if is_user(name) { Spec::UserId(name.into()) } else { Spec::UserName(name.into()) });
    }
    if let Some((channel, ts)) = text.split_once(':')
        && is_channel(channel)
        && valid_ts(ts)
    {
        return plain(Spec::Message { channel: channel.into(), ts: ts.into(), thread: None });
    }
    if is_channel(text) {
        return plain(Spec::ChannelId(text.into()));
    }
    if is_user(text) {
        return plain(Spec::UserId(text.into()));
    }
    if is_file(text) {
        return plain(Spec::File(text.into()));
    }
    if handles::looks_like_handle(text) {
        let number = handles::decode(text);
        let shown = clean_line(text);
        return match number {
            Some(number) => plain(Spec::Handle(number)),
            None => Err(bad(format!("{shown} is not a handle. Copy it exactly from slka output"))),
        };
    }
    if text.is_empty() || text.contains(|c: char| c.is_whitespace() || ":#@".contains(c)) {
        return Err(bad(format!(
            "{} is not a target. Use general, @sato, a handle or a URL",
            clean_line(text)
        )));
    }
    plain(Spec::ChannelName(text.to_string()))
}

fn parse_url(url: &str) -> Result<Target> {
    let unknown = || bad("this is not a Slack message or channel link".into());
    let rest = &url["https://".len()..];
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let query = query.split('#').next().unwrap_or_default();
    let mut parts = path.split('#').next().unwrap_or_default().split('/');
    let host = parts.next().unwrap_or_default();
    let name = host.strip_suffix(".slack.com").ok_or_else(unknown)?;
    let parts: Vec<&str> = parts.filter(|p| !p.is_empty()).collect();
    let domain = (name != "app").then(|| name.split('.').next().unwrap_or(name).to_string());
    let spec = match parts[..] {
        ["archives", channel] | ["client", _, channel] if is_channel(channel) => {
            Spec::ChannelId(channel.into())
        }
        ["archives", channel, message] if is_channel(channel) => {
            let digits =
                message.strip_prefix('p').filter(|d| d.len() > 6 && d.is_ascii()).ok_or_else(unknown)?;
            let (seconds, fraction) = digits.split_at(digits.len() - 6);
            let ts = format!("{seconds}.{fraction}");
            if !valid_ts(&ts) {
                return Err(unknown());
            }
            let thread = query.split('&').find_map(|p| p.strip_prefix("thread_ts="));
            let thread = thread.filter(|t| valid_ts(t) && *t != ts).map(str::to_string);
            Spec::Message { channel: channel.into(), ts, thread }
        }
        ["team", user] if is_user(user) => Spec::UserId(user.into()),
        ["files", user, file, ..] if is_user(user) && is_file(file) => Spec::File(file.into()),
        _ => return Err(unknown()),
    };
    Ok(Target { spec, domain })
}

/// `2h`, `2026-12-01`, `2026-12-01T09:30` or a Slack timestamp, as a Slack
/// timestamp. `None` means it must be a message.
pub fn parse_time(text: &str, now: Timestamp, zone: &TimeZone) -> Result<Option<String>> {
    if valid_ts(text) {
        return Ok(Some(text.to_string()));
    }
    let stamp = |t: Timestamp| Ok(Some(format!("{}.{:06}", t.as_second(), t.subsec_microsecond())));
    let units = [('s', 1), ('m', 60), ('h', 3600), ('d', 86_400), ('w', 604_800)];
    for (unit, seconds) in units {
        if let Some(count) = text.strip_suffix(unit)
            && !count.is_empty()
            && count.bytes().all(|b| b.is_ascii_digit())
        {
            let past = count.parse::<i64>().ok().and_then(|n| n.checked_mul(seconds));
            let time = past.and_then(|s| Timestamp::from_second(now.as_second() - s).ok());
            return match time.filter(|t| t.as_second() >= 0) {
                Some(time) => stamp(time),
                None => Err(Error::Usage(format!("{text} is too long ago"))),
            };
        }
    }
    if text.starts_with(|c: char| c.is_ascii_digit()) {
        let time = text
            .parse::<civil::DateTime>()
            .or_else(|_| text.parse::<civil::Date>().map(|d| d.to_datetime(civil::Time::midnight())))
            .and_then(|t| t.to_zoned_datetime(zone.clone()));
        return match time {
            Ok(time) => stamp(time.timestamp()),
            Err(_) => {
                let shown = clean_line(text);
                Err(Error::Usage(format!("{shown} is not a time. Use 2h, 3d, 2026-12-01 or a message")))
            }
        };
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(text: &str) -> Spec {
        parse(text).unwrap().spec
    }

    fn message(ts: &str, thread: Option<&str>) -> Spec {
        Spec::Message { channel: "C0ABC1234".into(), ts: ts.into(), thread: thread.map(Into::into) }
    }

    #[test]
    fn reads_every_form() {
        assert_eq!(spec("general"), Spec::ChannelName("general".into()));
        assert_eq!(spec("#一般"), Spec::ChannelName("一般".into()));
        assert_eq!(spec("@鈴木 花子"), Spec::UserName("鈴木 花子".into()));
        assert_eq!(spec("@U0ABC1234"), Spec::UserId("U0ABC1234".into()));
        assert_eq!(spec("U0ABC1234"), Spec::UserId("U0ABC1234".into()));
        assert_eq!(spec("C0ABC1234"), Spec::ChannelId("C0ABC1234".into()));
        assert_eq!(spec("C0ABC1234:1733351234.567890"), message("1733351234.567890", None));
        assert_eq!(spec("F0ABC1234"), Spec::File("F0ABC1234".into()));
        let handle = handles::encode(77).unwrap();
        assert_eq!(spec(&handle), Spec::Handle(77));
        for wrong in ["", "#", "@", "two words", "General", "RiverStone", "a:b", "C0ABC1234:17"] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn reads_links() {
        let link = "https://acme.slack.com/archives/C0ABC1234/p1733351234567890";
        assert_eq!(parse(link).unwrap().domain.as_deref(), Some("acme"));
        assert_eq!(spec(link), message("1733351234.567890", None));
        assert_eq!(
            spec(&format!("{link}?thread_ts=1733350000.000100&cid=C0ABC1234")),
            message("1733351234.567890", Some("1733350000.000100"))
        );
        assert_eq!(spec("https://acme.slack.com/archives/C0ABC1234"), Spec::ChannelId("C0ABC1234".into()));
        let file = parse("https://acme.slack.com/files/U0ABC1234/F0ABC1234/a_b.png").unwrap();
        assert_eq!(file, Target { spec: Spec::File("F0ABC1234".into()), domain: Some("acme".into()) });
        let client = parse("https://app.slack.com/client/T0ABC1234/C0ABC1234").unwrap();
        assert_eq!(client, Target { spec: Spec::ChannelId("C0ABC1234".into()), domain: None });
        for wrong in [
            "https://example.com/archives/C0ABC1234",
            "https://slack.com.example.com/archives/C0ABC1234",
            "https://acme.slack.com/archives/C0ABC1234/p17",
            "https://acme.slack.com/archives/C0ABC1234/p日本語日本語",
            "https://acme.slack.com/",
            "https://acme.slack.com/files/U0ABC1234/X0ABC1234/a.png",
        ] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn reads_times() {
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let zone = TimeZone::fixed(jiff::tz::offset(9));
        let time = |t: &str| parse_time(t, now, &zone);
        assert_eq!(time("2h").unwrap().unwrap(), "1799992800.000000");
        assert_eq!(time("1w").unwrap().unwrap(), "1799395200.000000");
        assert_eq!(time("1733351234.567890").unwrap().unwrap(), "1733351234.567890");
        assert_eq!(time("2026-12-01").unwrap().unwrap(), "1796050800.000000");
        assert_eq!(time("2026-12-01T09:30").unwrap().unwrap(), "1796085000.000000");
        assert_eq!(time("2026-12-01 09:30").unwrap().unwrap(), "1796085000.000000");
        assert_eq!(time("RiverStoneCloud").unwrap(), None);
        assert_eq!(time("https://acme.slack.com/x").unwrap(), None);
        for wrong in ["2026-13-01", "12", "99999999999999999999d", "999999d"] {
            assert!(time(wrong).is_err(), "{wrong}");
        }
    }
}
