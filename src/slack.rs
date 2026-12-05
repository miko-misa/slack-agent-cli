//! HTTP, deadlines, retries, and what a failed request means (docs/DESIGN.md
//! chapter 9). This is the only place that uses the token.

use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, BodyReader, Timeout};

use crate::error::{Error, Result};
use crate::token::{SecretToken, mask};

const CONNECT: Duration = Duration::from_secs(5);
const REQUEST: Duration = Duration::from_secs(20);
const COMMAND: Duration = Duration::from_secs(60);
const MAX_BODY: u64 = 10 << 20;
const RETRIES: u32 = 2;
/// The only server that receives the token besides the API.
const FILES: &str = "files.slack.com";
const REDIRECTS: usize = 3;

/// Refusals about authentication, permission or the form of the request. The
/// documentation of all five methods in `WRITES` lists them.
const REFUSED: &[&str] = &[
    "access_denied",
    "accesslimited",
    "account_inactive",
    "deprecated_endpoint",
    "ekm_access_denied",
    "enterprise_is_restricted",
    "invalid_arg_name",
    "invalid_arguments",
    "invalid_array_arg",
    "invalid_auth",
    "invalid_charset",
    "invalid_form_data",
    "invalid_post_type",
    "method_deprecated",
    "missing_argument",
    "missing_post_type",
    "missing_scope",
    "no_permission",
    "not_allowed_token_type",
    "not_authed",
    "org_login_required",
    "team_access_not_granted",
    "token_expired",
    "token_revoked",
    "two_factor_setup_required",
    "unknown_method",
];

/// Refusals about the target or the content, as documented on 2026-12-05 for the
/// five methods in `WRITES`. Anything else might have done part of its work.
const REFUSED_WRITE: &[&str] = &[
    "already_reacted",
    "app_access_restricted",
    "bad_timestamp",
    "block_mismatch",
    "cannot_reply_to_message",
    "cant_delete_message",
    "cant_update_message",
    "channel_not_found",
    "edit_window_closed",
    "external_channel_migrating",
    "invalid_blocks",
    "invalid_blocks_format",
    "invalid_channel_id",
    "invalid_name",
    "is_archived",
    "is_inactive",
    "markdown_text_conflict",
    "message_not_found",
    "messages_tab_disabled",
    "msg_blocks_too_long",
    "msg_too_long",
    "no_access",
    "no_item_specified",
    "no_reaction",
    "no_text",
    "not_in_channel",
    "not_reactable",
    "posting_to_channel_denied",
    "restricted_action",
    "restricted_action_non_threadable_channel",
    "restricted_action_read_only_channel",
    "restricted_action_thread_locked",
    "restricted_action_thread_only_channel",
    "streaming_state_conflict",
    "thread_locked",
    "too_many_emoji",
    "too_many_reactions",
];

const WRITES: &[&str] =
    &["chat.postMessage", "chat.update", "chat.delete", "reactions.add", "reactions.remove"];

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Read,
    Write,
}

pub enum Body<'a> {
    Form(&'a [(&'a str, &'a str)]),
    Json(&'a str),
}

pub struct Reply {
    pub text: String,
    pub json: Value,
    pub scopes: String,
}

/// Why one attempt did not produce a JSON reply.
#[derive(Debug)]
enum Failure {
    NotSent(String),
    Limited(Duration),
    /// The request went out, and then something broke.
    Lost(String),
}

/// A file transfer that has started.
pub struct Download {
    /// The media type of the reply, in lower case, without parameters.
    pub kind: String,
    pub body: BodyReader<'static>,
}

pub struct Client {
    agent: Agent,
    base: String,
    pub deadline: Instant,
}

impl Client {
    pub fn new() -> Client {
        let base = base();
        let config = Agent::config_builder()
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::Rustls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .https_only(!cfg!(debug_assertions))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_resolve(Some(CONNECT))
            .timeout_connect(Some(CONNECT))
            .user_agent(concat!("slka/", env!("CARGO_PKG_VERSION")))
            .build();
        Client { agent: config.into(), base, deadline: Instant::now() + COMMAND }
    }

    /// Calls a method and requires `"ok": true`.
    pub fn call(
        &self,
        token: &SecretToken,
        kind: Kind,
        method: &str,
        params: &[(&str, &str)],
    ) -> Result<Value> {
        let reply = self.send(token, kind, method, Body::Form(params))?;
        match failure(kind, method, &reply.json) {
            None => Ok(reply.json),
            Some(error) => Err(error),
        }
    }

    /// Calls a method and returns whatever JSON came back.
    pub fn send(&self, token: &SecretToken, kind: Kind, method: &str, body: Body) -> Result<Reply> {
        let mut tries = 0;
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Network(format!("{method}: not sent, the 60 seconds are over")));
            }
            let failure = match self.attempt(token, method, &body, left.min(REQUEST)) {
                Ok(reply) => return Ok(reply),
                Err(failure) => failure,
            };
            let left = self.deadline.saturating_duration_since(Instant::now());
            match failure {
                Failure::Limited(wait) if wait < left => sleep(wait),
                Failure::Limited(wait) => {
                    return Err(Error::Slack {
                        error: "ratelimited".into(),
                        detail: format!("{method}: try again in {} s", wait.as_secs()),
                    });
                }
                Failure::Lost(why) if kind == Kind::Write => {
                    return Err(Error::Unknown(format!("{method}: {why}; it may have been done")));
                }
                Failure::NotSent(why) | Failure::Lost(why) => {
                    tries += 1;
                    let pause = Duration::from_millis(400) * tries;
                    if tries > RETRIES || pause >= left {
                        return Err(Error::Network(format!("{method}: {why}")));
                    }
                    sleep(pause);
                }
            }
        }
    }

    fn attempt(
        &self,
        token: &SecretToken,
        method: &str,
        body: &Body,
        limit: Duration,
    ) -> std::result::Result<Reply, Failure> {
        let (kind, data) = match body {
            Body::Form(params) => ("application/x-www-form-urlencoded", form(params)),
            Body::Json(text) => ("application/json; charset=utf-8", text.to_string()),
        };
        let mut response = self
            .agent
            .post(format!("{}{method}", self.base))
            .config()
            .timeout_global(Some(limit))
            .build()
            .header("Authorization", format!("Bearer {}", token.expose()))
            .header("Content-Type", kind)
            .send(&data)
            .map_err(classify)?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
        };
        let retry = Duration::from_secs(header("retry-after").trim().parse().unwrap_or(5).max(1));
        let scopes = header("x-oauth-scopes");
        if status == 429 {
            return Err(Failure::Limited(retry));
        }
        if status != 200 {
            return Err(Failure::Lost(format!("HTTP {status}")));
        }
        let text = response.body_mut().with_config().limit(MAX_BODY).read_to_string();
        let text = text.map_err(|e| Failure::Lost(describe(&e)))?;
        let json: Value = serde_json::from_str(&text)
            .map_err(|_| Failure::Lost("the reply was not complete JSON".into()))?;
        if json["ok"] == false && matches!(json["error"].as_str(), Some("ratelimited" | "rate_limited")) {
            return Err(Failure::Limited(retry));
        }
        Ok(Reply { text, json, scopes })
    }

    /// Starts to download a file from Slack's file server. Every address, the
    /// first one and each redirect, must pass `allowed` before a request is made,
    /// so the token never goes anywhere else. Ends by the deadline, body included.
    pub fn download(&self, token: &SecretToken, url: &str, deadline: Instant) -> Result<Download> {
        let test = test_origin();
        let mut uri: Uri =
            url.parse().map_err(|_| refused("Slack gave a download address that is not valid"))?;
        for hop in 0..=REDIRECTS {
            if !allowed(&uri, test.as_ref()) {
                let host = host(&uri);
                return Err(refused(&if hop == 0 {
                    format!("the file is on {host}, not on Slack; the token was not sent there")
                } else {
                    format!(
                        "Slack sent this to {host} instead of the file (no access?); the token was not sent there"
                    )
                }));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Network(format!("{FILES}: no time left")));
            }
            let response = self
                .agent
                .get(uri.clone())
                .config()
                .timeout_global(Some(left))
                .build()
                .header("Authorization", format!("Bearer {}", token.expose()))
                .call()
                .map_err(|e| Error::Network(format!("{FILES}: {}", describe(&e))))?;
            let status = response.status().as_u16();
            let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok());
            match status {
                200 => {
                    let kind = header("content-type").unwrap_or_default();
                    let kind = kind.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
                    return Ok(Download { kind, body: response.into_body().into_with_config().reader() });
                }
                301 | 302 | 303 | 307 | 308 => {
                    let next = header("location").and_then(|l| redirect(&uri, l));
                    uri = next.ok_or_else(|| refused("Slack redirected to an address that is not valid"))?;
                }
                429 => {
                    let wait = header("retry-after").and_then(|v| v.trim().parse().ok()).unwrap_or(5u64);
                    let detail = format!("{FILES}: try again in {wait} s");
                    return Err(Error::Slack { error: "ratelimited".into(), detail });
                }
                500.. => return Err(Error::Network(format!("{FILES} answered HTTP {status}"))),
                _ => {
                    let error = match status {
                        401 | 403 => "no_access",
                        404 | 410 => "file_not_found",
                        _ => "bad_reply",
                    };
                    let detail = format!("{FILES} answered HTTP {status}");
                    return Err(Error::Slack { error: error.into(), detail });
                }
            }
        }
        Err(refused("Slack redirected too often"))
    }
}

fn refused(detail: &str) -> Error {
    Error::Slack { error: "not_downloaded".into(), detail: detail.into() }
}

/// Whether the token may be sent to this address: HTTPS to files.slack.com on
/// the usual port, with nothing that a parser could read in two ways. `test` is
/// the fake Slack of the tests; release builds never have one.
pub fn allowed(uri: &Uri, test: Option<&Uri>) -> bool {
    let Some(authority) = uri.authority() else { return false };
    if authority.as_str().contains('@') {
        return false;
    }
    if let Some(test) = test
        && uri.scheme() == test.scheme()
        && Some(authority) == test.authority()
    {
        return true;
    }
    let authority = authority.as_str().to_ascii_lowercase();
    uri.scheme_str() == Some("https") && (authority == FILES || authority == format!("{FILES}:443"))
}

/// Where a redirect leads. Only full addresses and paths on the same server are
/// understood; anything else is refused.
fn redirect(from: &Uri, location: &str) -> Option<Uri> {
    if location.starts_with('/') && !location.starts_with("//") {
        return format!("{}://{}{location}", from.scheme_str()?, from.authority()?).parse().ok();
    }
    let uri: Uri = location.parse().ok()?;
    (uri.scheme().is_some() && uri.authority().is_some()).then_some(uri)
}

/// Only the host is ever shown: the rest of an address can carry a signature.
fn host(uri: &Uri) -> String {
    let host: String = uri.host().unwrap_or("an unknown place").chars().take(80).collect();
    crate::render::clean_line(&host)
}

/// How long one file may take: a minute, and ten seconds for every megabyte, up
/// to half an hour. Tests can make it shorter.
pub fn transfer_time(bytes: u64) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(seconds) = std::env::var("SLKA_TEST_DEADLINE").ok().and_then(|s| s.parse().ok()) {
        return Duration::from_secs_f64(seconds);
    }
    Duration::from_secs((60 + bytes / 100_000).min(1800))
}

/// Why reading a download stopped.
pub fn reason(error: &std::io::Error) -> String {
    match error.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()) {
        Some(error) => describe(error),
        None => mask(&error.to_string()),
    }
}

fn test_origin() -> Option<Uri> {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("SLKA_TEST_URL") {
        return url.parse().ok();
    }
    None
}

/// The error for an `"ok": false` reply, or `None` for success.
pub fn failure(kind: Kind, method: &str, json: &Value) -> Option<Error> {
    if json["ok"] == true {
        return None;
    }
    let Some(name) = json["error"].as_str() else {
        let why = format!("{method}: the reply has no result");
        return Some(if kind == Kind::Write { Error::Unknown(why) } else { Error::Network(why) });
    };
    let name = mask(name);
    let refused = REFUSED.contains(&name.as_str())
        || (WRITES.contains(&method) && REFUSED_WRITE.contains(&name.as_str()));
    if kind == Kind::Write && !refused {
        return Some(Error::Unknown(format!(
            "{method}: Slack answered {name}; part of it may have been done"
        )));
    }
    let detail = match name.as_str() {
        "missing_scope" => format!(
            "needs {}. Add it in your Slack app, reinstall, then: slka auth",
            json["needed"].as_str().unwrap_or("another scope")
        ),
        "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive" => {
            "the token no longer works. Run: slka auth".into()
        }
        "msg_too_long" => "the limit is 12,000 characters".into(),
        _ => match json["response_metadata"]["messages"][0].as_str() {
            Some(message) => format!("{method}: {}", mask(message)),
            None => method.to_string(),
        },
    };
    Some(Error::Slack { error: name, detail })
}

/// Decides whether a request can have reached Slack. Only errors that cannot come
/// after the connection was made count as "not sent": ureq finishes the TLS
/// handshake before it writes, and rustls checks the certificate during it.
/// "Host unreachable" is not one of them, since an open connection can report it.
fn classify(error: ureq::Error) -> Failure {
    let why = describe(&error);
    let not_sent = match &error {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::InvalidProxyUrl
        | ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::Tls(_)
        | ureq::Error::Timeout(Timeout::Resolve | Timeout::Connect) => true,
        ureq::Error::Io(e) => {
            e.kind() == std::io::ErrorKind::ConnectionRefused
                || why.starts_with("io: invalid peer certificate")
        }
        _ => false,
    };
    if not_sent { Failure::NotSent(why) } else { Failure::Lost(why) }
}

fn describe(error: &ureq::Error) -> String {
    match error {
        ureq::Error::Timeout(_) => "no reply in time".into(),
        ureq::Error::BodyExceedsLimit(_) => "the reply is larger than 10 MB".into(),
        other => mask(&other.to_string()),
    }
}

/// Tests talk to a local server. Release builds can only talk to Slack.
fn base() -> String {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("SLKA_TEST_URL") {
        return url;
    }
    "https://slack.com/api/".into()
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn form(params: &[(&str, &str)]) -> String {
    let pairs: Vec<String> = params.iter().map(|(k, v)| format!("{}={}", escape(k), escape(v))).collect();
    pairs.join("&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exit(method: &str, error: &str) -> u8 {
        failure(Kind::Write, method, &json!({"ok": false, "error": error})).unwrap().exit()
    }

    #[test]
    fn only_known_refusals_count_as_unchanged() {
        assert_eq!(exit("chat.update", "invalid_auth"), 1);
        assert_eq!(exit("chat.update", "edit_window_closed"), 1);
        assert_eq!(exit("some.method", "missing_scope"), 1);
        // The same name on a method whose documentation was not read.
        assert_eq!(exit("some.method", "channel_not_found"), 3);
        for doubtful in [
            "internal_error",
            "fatal_error",
            "update_failed",
            "some_files_not_deleted",
            "request_timeout",
            "service_unavailable",
            "invalid_something_new",
            "new_conflict",
        ] {
            assert_eq!(exit("chat.update", doubtful), 3, "{doubtful}");
        }
        assert!(failure(Kind::Write, "chat.update", &json!({"ok": true})).is_none());
        assert_eq!(failure(Kind::Write, "chat.update", &json!({})).unwrap().exit(), 3);
        assert_eq!(
            failure(Kind::Read, "x.y", &json!({"ok": false, "error": "fatal_error"})).unwrap().exit(),
            1
        );
    }

    fn uri(text: &str) -> Uri {
        text.parse().unwrap()
    }

    #[test]
    fn sends_the_token_only_to_slack_files() {
        let ok = |text: &str| text.parse::<Uri>().is_ok_and(|u| allowed(&u, None));
        for good in [
            "https://files.slack.com/files-pri/T1-F1/a.png",
            "https://FILES.Slack.com/files-pri/T1-F1/download/a.png",
            "https://files.slack.com:443/x",
        ] {
            assert!(ok(good), "{good}");
        }
        for bad in [
            "http://files.slack.com/x",
            "https://files.slack.com.evil.example/x",
            "https://evil.example/files.slack.com",
            "https://files.slack.com@evil.example/x",
            "https://user:pw@files.slack.com/x",
            "https://files.slack.com:444/x",
            "https://files.slack.com:0443/x",
            "https://files.slack.com:/x",
            "https://files.slack.com:abc/x",
            "https://files.slack.com./x",
            "https://files%2eslack.com/x",
            "https://fіles.slack.com/x",
            "https://xn--fles-ojd.slack.com/x",
            "https://files.slack.com\\@evil.example/x",
            "https://slack.com/x",
            "https://acme.slack.com/x",
            "https://slack-files.com/x",
            "/files-pri/x",
            "//files.slack.com/x",
            "files.slack.com/x",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        // The fake Slack counts only in tests, and only with its exact origin.
        let test = uri("http://127.0.0.1:4000/api/");
        assert!(allowed(&uri("http://127.0.0.1:4000/files/a"), Some(&test)));
        assert!(!allowed(&uri("http://127.0.0.1:4001/files/a"), Some(&test)));
        assert!(!allowed(&uri("https://127.0.0.1:4000/files/a"), Some(&test)));
        assert!(!allowed(&uri("http://localhost:4000/files/a"), Some(&test)));
        assert!(allowed(&uri("https://files.slack.com/a"), Some(&test)));
    }

    #[test]
    fn follows_redirects_only_as_written() {
        let from = uri("https://files.slack.com/files-pri/T1-F1/a.png");
        let to = |l: &str| redirect(&from, l).map(|u| u.to_string());
        assert_eq!(
            to("/files-pri/T1-F1/b.png").as_deref(),
            Some("https://files.slack.com/files-pri/T1-F1/b.png")
        );
        assert_eq!(to("https://acme.slack.com/?redir=x").as_deref(), Some("https://acme.slack.com/?redir=x"));
        // Only full addresses and paths from the root are understood.
        for bad in [
            "//evil.example/x",
            "//files.slack.com/b.png",
            "b.png",
            "../b.png",
            "",
            "evil.example/x",
            "https://",
        ] {
            assert!(redirect(&from, bad).is_none(), "{bad}");
        }
        let odd = redirect(&from, "/\\evil.example/x");
        assert!(odd.is_none_or(|u| u.host() == Some("files.slack.com")));
        assert_eq!(host(&uri("https://acme.slack.com/?sig=secret")), "acme.slack.com");
    }

    #[test]
    fn gives_big_files_more_time() {
        assert_eq!(transfer_time(0), Duration::from_secs(60));
        assert_eq!(transfer_time(1_000_000), Duration::from_secs(70));
        assert_eq!(transfer_time(100_000_000), Duration::from_secs(1060));
        assert_eq!(transfer_time(4_000_000_000), Duration::from_secs(1800));
    }

    #[test]
    fn encodes_forms() {
        assert_eq!(form(&[("a", "1 &=+"), ("b", "日")]), "a=1%20%26%3D%2B&b=%E6%97%A5");
    }
}
