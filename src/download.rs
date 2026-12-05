//! `download`: saves attached files (docs/DESIGN.md 5.3 and 9.5). The token is
//! used only inside `slack::Client`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use crate::error::{Error, Result};
use crate::names::is_file;
use crate::out::{self, Out};
use crate::render::{clean, clean_line};
use crate::session::{App, parallel};
use crate::slack::{self, Kind};
use crate::store;
use crate::target::Spec;
use crate::token::{Workspace, mask};

pub const DEFAULT_MAX: u64 = 100_000_000;
pub const MAX: u64 = 4_000_000_000;
/// Bytes in a saved name, the ID included. File systems allow 255.
const NAME_BYTES: usize = 160;

/// A file to fetch.
struct Want<'a> {
    ws: &'a Workspace,
    id: String,
}

enum Step<'a> {
    /// A target that named no file. The text is what the user typed.
    Failed(String, Error),
    File(Want<'a>),
}

/// What `files.info` said about a file that may be downloaded.
struct Plan {
    name: String,
    url: String,
    /// `None` when Slack did not say. Zero is a real size.
    size: Option<u64>,
    mimetype: String,
}

pub fn run(
    app: &App,
    home: &Path,
    targets: &[String],
    dir: Option<&str>,
    max: u64,
    out: &mut Out,
) -> Result<u8> {
    let folder = folder(home, dir)?;
    // Everything Slack is asked comes first, so that a slow transfer cannot use
    // up the time of the questions. Each transfer then has its own deadline.
    let mut steps = Vec::new();
    let mut seen = HashSet::new();
    for target in targets {
        match files_of(app, target) {
            Err(error) => steps.push(Step::Failed(target.clone(), error)),
            Ok(found) => {
                let new = found.into_iter().filter(|w| seen.insert((w.ws.team.clone(), w.id.clone())));
                steps.extend(new.map(Step::File));
            }
        }
    }
    let plans = parallel(&steps, |step| match step {
        Step::File(want) => Some(plan(app, want, max)),
        Step::Failed(..) => None,
    });
    let order: Vec<usize> = (0..steps.len()).collect();
    let saved = parallel(&order, |&i| match (&steps[i], &plans[i]) {
        (Step::File(want), Some(Ok(plan))) => Some(save(app, want, plan, &folder, max)),
        _ => None,
    });
    let mut codes = Vec::new();
    for ((step, plan), saved) in steps.into_iter().zip(plans).zip(saved) {
        let (label, result) = match (step, plan, saved) {
            (Step::Failed(target, error), ..) => (target, Err(error)),
            (Step::File(want), Some(Ok(plan)), Some(result)) => (want.id, result.map(|s| (plan, s))),
            (Step::File(want), Some(Err(error)), _) => (want.id, Err(error)),
            (Step::File(want), ..) => (want.id, Err(Error::Local("nothing was done".into()))),
        };
        codes.push(match result {
            Ok((plan, (path, bytes))) => {
                out.saved(&label, &plan.name, &path.to_string_lossy(), bytes, &plan.mimetype);
                0
            }
            Err(error) => {
                out.error(&error, Some(&label), None);
                error.exit()
            }
        });
    }
    let first = codes.first().copied().unwrap_or(0);
    Ok(if codes.iter().all(|c| *c == first) { first } else { 3 })
}

/// The folder to save in. Nobody but the user may be able to change it.
fn folder(home: &Path, dir: Option<&str>) -> Result<PathBuf> {
    let folder = match dir {
        None => {
            let made = store::private_dir(home, &[".cache", "slka", "files"], true)?;
            made.ok_or_else(|| Error::Local("~/.cache/slka/files: could not be made".into()))?.0
        }
        Some(dir) => {
            let shown = clean_line(dir);
            let fail = |what: &dyn std::fmt::Display| Error::Local(format!("{shown}: {what}"));
            let real = Path::new(dir).canonicalize().map_err(|e| fail(&e))?;
            let owner = fs::metadata(home).map_err(|e| fail(&e))?.uid();
            store::guarded(&real, owner).map_err(|e| fail(&e))?;
            real
        }
    };
    // The path is printed as it is, so it must be one plain line that the last
    // check for tokens leaves alone.
    match folder.to_str() {
        Some(text) if clean(text) == text && mask(text) == text && !text.contains(['\n', '\t']) => Ok(folder),
        _ => Err(Error::Local(
            "the folder's path has characters that cannot be shown; use another folder".into(),
        )),
    }
}

fn files_of<'a>(app: &'a App<'a>, target: &str) -> Result<Vec<Want<'a>>> {
    let (mut s, spec, record) = app.open(target)?;
    let ws = s.ws;
    if let Spec::File(id) = spec {
        return Ok(vec![Want { ws, id }]);
    }
    let aim = s.message(spec, record)?;
    let message = s.fetch(&aim.channel, &aim.ts)?;
    if message.files.is_empty() {
        return Err(Error::Target("this message has no files".into(), Vec::new()));
    }
    Ok(message.files.into_iter().map(|f| Want { ws, id: f.id }).collect())
}

fn refused(error: &str, detail: String) -> Error {
    Error::Slack { error: error.into(), detail }
}

fn plan(app: &App, want: &Want, max: u64) -> Result<Plan> {
    let id = want.id.as_str();
    if !is_file(id) {
        return Err(refused("bad_reply", "Slack named the file with an ID that is not valid".into()));
    }
    let reply = app.client.call(&want.ws.token, Kind::Read, "files.info", &[("file", id)])?;
    let file = &reply["file"];
    let text = |key: &str| file[key].as_str().unwrap_or_default();
    if text("id") != id {
        return Err(refused("bad_reply", "files.info answered about another file".into()));
    }
    let shown = |text: &str| clean_line(&text.chars().take(40).collect::<String>());
    let mode = text("mode");
    if file["is_external"] == true || mode == "external" {
        return Err(refused(
            "external_file",
            "the file is stored outside Slack; open its link instead".into(),
        ));
    }
    if matches!(mode, "tombstone" | "hidden_by_limit") {
        return Err(refused("no_file", format!("Slack keeps no content for this file ({})", shown(mode))));
    }
    let access = text("file_access");
    if !access.is_empty() && access != "visible" {
        return Err(refused("no_access", format!("Slack limits this file ({})", shown(access))));
    }
    let url = [text("url_private_download"), text("url_private")].into_iter().find(|u| !u.is_empty());
    let url =
        url.ok_or_else(|| refused("no_file", "Slack gives no download address for this file".into()))?;
    let size = file["size"].as_u64();
    if let Some(size) = size
        && size > max
    {
        let next = if size <= MAX {
            format!("add --max {}MB", size.div_ceil(1_000_000))
        } else {
            "4GB is the most".into()
        };
        return Err(Error::Usage(format!(
            "the file has {}, over --max {}; {next}",
            out::size(size),
            out::size(max)
        )));
    }
    let name = [text("name"), text("title")].into_iter().find(|n| !n.is_empty()).unwrap_or("file");
    Ok(Plan { name: name.into(), url: url.into(), size, mimetype: text("mimetype").into() })
}

fn save(app: &App, want: &Want, plan: &Plan, folder: &Path, max: u64) -> Result<(PathBuf, u64)> {
    let deadline = Instant::now() + slack::transfer_time(plan.size.unwrap_or(max));
    let mut download = app.client.download(&want.ws.token, &plan.url, deadline)?;
    // Not proof of anything about access, but certainly not the file.
    if download.kind == "text/html" && !plan.mimetype.eq_ignore_ascii_case("text/html") {
        let detail = "Slack sent a web page instead of the file; you may have no access to it".into();
        return Err(refused("no_access", detail));
    }
    let path = folder.join(file_name(&want.id, &plan.name));
    let shown = path.to_string_lossy();
    if mask(&shown) != shown {
        return Err(Error::Local("the path would be printed differently; use another folder".into()));
    }
    let (temp, mut file) = temporary(folder, &want.id)?;
    let result = copy(&mut download.body, &mut file, plan.size, max).and_then(|bytes| {
        file.sync_all().and_then(|()| fs::rename(&temp, &path)).map_err(|e| local(folder, e))?;
        Ok(bytes)
    });
    // Only the file made here is removed. A file saved before stays as it was.
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    Ok((path, result?))
}

fn local(folder: &Path, error: impl std::fmt::Display) -> Error {
    Error::Local(format!("{}: {error}", folder.to_string_lossy()))
}

/// A new file that nobody else has opened. Its name differs for every process
/// and file, so that two downloads of the same file do not meet.
fn temporary(folder: &Path, id: &str) -> Result<(PathBuf, File)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    for _ in 0..20 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!(".{id}-{}-{n}.part", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(local(folder, e)),
        }
    }
    Err(local(folder, "no free name for a temporary file"))
}

/// Copies the body, and stops as soon as it is longer than it may be. The
/// bytes are counted after decompression, as they are saved.
fn copy(body: &mut impl Read, to: &mut File, size: Option<u64>, max: u64) -> Result<u64> {
    let limit = size.unwrap_or(max);
    let mut buffer = vec![0; 64 << 10];
    let mut total: u64 = 0;
    loop {
        let n = match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Network(format!("the transfer stopped: {}", slack::reason(&e)))),
        };
        total += n as u64;
        if total > limit {
            return Err(match size {
                Some(size) => {
                    refused("bad_reply", format!("Slack sent more than the {size} bytes of the file"))
                }
                None => Error::Usage(format!("the file is larger than --max {}", out::size(max))),
            });
        }
        to.write_all(&buffer[..n]).map_err(|e| Error::Local(format!("writing the file: {e}")))?;
    }
    match size {
        Some(size) if total != size => Err(Error::Network(format!("only {total} of {size} bytes arrived"))),
        _ => Ok(total),
    }
}

/// `<ID>-<name>`: letters, digits, `-`, `_` and `.` of the name, cut to fit, with
/// a short extension kept. The ID in front means it never starts with a dot.
pub fn file_name(id: &str, name: &str) -> String {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && (1..=10).contains(&ext.len())
                && ext.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (stem, Some(ext))
        }
        _ => (name, None),
    };
    // A token in the name would be hidden in the output, which would then name
    // a file that does not exist. An extension is too short to be one.
    let mut kept = String::new();
    for c in mask(stem).chars() {
        // Marks too, so that names written on a Mac keep their accents.
        let mark = ('\u{300}'..='\u{36f}').contains(&c) || matches!(c, '\u{3099}' | '\u{309a}');
        let c = if c.is_alphanumeric() || mark || matches!(c, '-' | '.') { c } else { '_' };
        if !(c == '_' && kept.ends_with('_')) {
            kept.push(c);
        }
    }
    let stem = kept.trim_matches(['.', '_']);
    let room = NAME_BYTES - id.len() - 1 - extension.map_or(0, |e| e.len() + 1);
    let mut cut = stem.len().min(room);
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    let stem = stem[..cut].trim_end_matches(['.', '_']);
    let stem = if stem.is_empty() { "file" } else { stem };
    match extension {
        Some(ext) => format!("{id}-{stem}.{ext}"),
        None => format!("{id}-{stem}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_inside_the_folder() {
        let id = "F0ABC1234";
        for (name, saved) in [
            ("page1.png", "F0ABC1234-page1.png"),
            ("../../etc/passwd", "F0ABC1234-etc_passwd"),
            (".bashrc", "F0ABC1234-bashrc"),
            ("..", "F0ABC1234-file"),
            ("", "F0ABC1234-file"),
            ("a\nb\r\tc.txt", "F0ABC1234-a_b_c.txt"),
            ("$(rm -rf ~).sh", "F0ABC1234-rm_-rf.sh"),
            ("議事録 2026-12-05.pdf", "F0ABC1234-議事録_2026-12-05.pdf"),
            ("report.tar.gz", "F0ABC1234-report.tar.gz"),
            ("noext.", "F0ABC1234-noext"),
            ("x.this-is-not-an-extension", "F0ABC1234-x.this-is-not-an-extension"),
            ("\u{202e}gnp.exe", "F0ABC1234-gnp.exe"),
            ("😀.png", "F0ABC1234-file.png"),
        ] {
            assert_eq!(file_name(id, name), saved, "{name:?}");
        }
        // NFD from a Mac keeps its marks.
        assert_eq!(file_name(id, "か\u{3099}.png"), "F0ABC1234-か\u{3099}.png");
        // Long names are cut on a character boundary, extension kept.
        let long = file_name(id, &format!("{}.jpeg", "𠀋".repeat(100)));
        assert!(
            long.len() <= NAME_BYTES && long.ends_with("𠀋.jpeg") && long.starts_with("F0ABC1234-𠀋"),
            "{long}"
        );
        let long = file_name(id, &"x".repeat(1000));
        assert_eq!(long.len(), NAME_BYTES);
        let secret = file_name(id, &format!("{}.png", crate::token::tests::fake("p", 1)));
        assert_eq!(secret, "F0ABC1234-masked.png");
        let secret = file_name(id, &format!("{}.png", crate::token::tests::fake("p", 1)));
        assert_eq!(secret, "F0ABC1234-masked.png");
        for name in ["a/b", "a\\b", "a\0b", "/", "\u{0}"] {
            let saved = file_name(id, name);
            assert!(!saved.contains(['/', '\\', '\0']) && saved != "." && saved != "..", "{saved}");
        }
    }

    #[test]
    fn copies_exactly_what_was_announced() {
        let dir = std::env::temp_dir().join(format!("slka-copy-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x");
        let run = |data: &[u8], size: Option<u64>, max: u64| {
            let mut file = File::create(&path).unwrap();
            copy(&mut &data[..], &mut file, size, max).map_err(|e| e.code().to_string())
        };
        assert_eq!(run(b"12345", Some(5), 5), Ok(5));
        assert_eq!(run(b"", Some(0), 5), Ok(0));
        assert_eq!(run(b"123456", Some(5), 100), Err("bad_reply".into()));
        assert_eq!(run(b"1234", Some(5), 100), Err("network".into()));
        assert_eq!(run(b"123456", None, 5), Err("usage".into()));
        assert_eq!(run(b"12345", None, 5), Ok(5));
        fs::remove_dir_all(&dir).unwrap();
    }
}
