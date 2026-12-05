//! Turns `<@sato>` and `<#general>` in Markdown into IDs (docs/DESIGN.md 8.1).

use crate::error::{Error, Result};
use crate::names::{is_channel, is_user};

const MAX_NAMES: usize = 10;

#[derive(Debug, PartialEq)]
pub enum Piece<'a> {
    Text(&'a str),
    User(&'a str),
    Channel(&'a str),
}

/// Splits Markdown into text and mentions by name. Code is always text.
pub fn split(text: &str) -> Result<Vec<Piece<'_>>> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(length) = code(text, i) {
            i += length;
            continue;
        }
        if (rest.starts_with("<@") || rest.starts_with("<#"))
            && let Some(end) = rest.find(['>', '\n'])
            && rest.as_bytes()[end] == b'>'
        {
            let name = &rest[2..end];
            let piece = match rest.as_bytes()[1] {
                b'@' if !is_user(name) => Some(Piece::User(name)),
                b'#' if !is_channel(name) => Some(Piece::Channel(name)),
                _ => None,
            };
            if let Some(piece) = piece.filter(|_| !name.trim().is_empty()) {
                if start < i {
                    pieces.push(Piece::Text(&text[start..i]));
                }
                pieces.push(piece);
                start = i + end + 1;
            }
            i += end + 1;
            continue;
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    if start < text.len() {
        pieces.push(Piece::Text(&text[start..]));
    }
    let mut names: Vec<&Piece> = Vec::new();
    for piece in &pieces {
        if !matches!(piece, Piece::Text(_)) && !names.contains(&piece) {
            names.push(piece);
        }
    }
    if names.len() > MAX_NAMES {
        return Err(Error::Usage(format!("at most {MAX_NAMES} names per message; use IDs for the rest")));
    }
    Ok(pieces)
}

/// The length of the code that starts at `i`: a span, or a fence up to its end.
fn code(text: &str, i: usize) -> Option<usize> {
    let rest = &text[i..];
    let line_start = text[..i].rsplit('\n').next().is_some_and(|l| l.len() <= 3 && l.trim().is_empty());
    let mark = rest.chars().next().filter(|c| *c == '`' || (*c == '~' && line_start))?;
    let run = |s: &str| s.len() - s.trim_start_matches(mark).len();
    let length = run(rest);
    if length >= 3 && line_start {
        let mut at = rest.find('\n').map_or(rest.len(), |n| n + 1);
        while at < rest.len() {
            let line = &rest[at..];
            let end = line.find('\n').map_or(line.len(), |n| n + 1);
            let body = line[..end].trim();
            at += end;
            if run(body) >= length && run(body) == body.len() {
                break;
            }
        }
        return Some(at);
    }
    if mark == '~' {
        return None;
    }
    // A span ends at the next run of the same length.
    let mut at = length;
    while let Some(next) = rest[at..].find('`') {
        let close = run(&rest[at + next..]);
        at += next + close;
        if close == length {
            return Some(at);
        }
    }
    Some(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        let pieces = split(text).unwrap();
        let whole: String = pieces
            .iter()
            .map(|p| match p {
                Piece::Text(t) => t.to_string(),
                Piece::User(n) => format!("<@{n}>"),
                Piece::Channel(n) => format!("<#{n}>"),
            })
            .collect();
        assert_eq!(whole, text);
        pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Text(_) => None,
                Piece::User(n) => Some(format!("@{n}")),
                Piece::Channel(n) => Some(format!("#{n}")),
            })
            .collect()
    }

    #[test]
    fn finds_names_outside_code() {
        assert_eq!(names("<@sato> さんと<@鈴木 花子>、<#general>"), ["@sato", "@鈴木 花子", "#general"]);
        assert!(names("@sato <!here> <@U0ABC1234> <#C0ABC1234> a < b <@> <@x\ny>").is_empty());
        assert!(names("`<@sato>` ``a ` <@b>`` ```<@c>```").is_empty());
        assert_eq!(names("```\n<@a>\n```\n<@b>"), ["@b"]);
        assert!(names("```\n<@a>\n").is_empty());
        assert!(names("~~~\n<@a>\n~~~").is_empty());
        assert_eq!(names("~~<@a>~~ ` <@b>"), ["@a", "@b"]);
        assert_eq!(names("<@a> `x` <@b>"), ["@a", "@b"]);
    }

    #[test]
    fn limits_the_number_of_names() {
        let many: String = (0..11).map(|n| format!("<@user{n}>")).collect();
        assert!(split(&many).is_err());
        assert!(split(&"<@sato>".repeat(30)).is_ok());
    }
}
