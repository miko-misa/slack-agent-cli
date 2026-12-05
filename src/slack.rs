//! HTTP, deadlines, retries, and what a failed request means (docs/DESIGN.md
//! chapter 9). This is the only place that uses the token.

use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Timeout};

use crate::error::{Error, Result};
use crate::token::{SecretToken, mask};

const CONNECT: Duration = Duration::from_secs(5);
const REQUEST: Duration = Duration::from_secs(20);
const COMMAND: Duration = Duration::from_secs(60);
const MAX_BODY: u64 = 10 << 20;
const RETRIES: u32 = 2;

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

    #[test]
    fn encodes_forms() {
        assert_eq!(form(&[("a", "1 &=+"), ("b", "日")]), "a=1%20%26%3D%2B&b=%E6%97%A5");
    }
}
