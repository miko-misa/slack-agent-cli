//! Help texts. `ALL` is the command reference (docs/DESIGN.md 5.1) and has to stay
//! under 300 tokens; each of the others under 150.

pub const ALL: &str = "\
slka: use Slack as yourself. Details: slka help CMD
TARGET = general | @sato | RiverStoneCloud (message handle) | Slack URL or ID
read TARGET...       latest messages; for a message, its thread [-n 20] [--before X] [--after X] [--full]
search WORDS...      Slack syntax (in: from:me mentions:me after:) [-n 10] [-p PAGE] [-C N] up to N messages around each hit
post TARGET TEXT     for a message, replies in its thread
edit MSG TEXT        replace the whole text
edit MSG --sub OLD NEW   replace one exact match, keep formatting
delete MSG...
react MSG EMOJI [--remove]
download FILE|MSG... save attached files, print their paths [-o DIR] [--max 100MB]
find TEXT            channels and people by name
api METHOD [k=v...]  any Slack Web API method, JSON output [--body JSON]
auth                 add or check a token
X = message, 2h, 3d or 2026-12-01. TEXT is Markdown, \"-\" reads stdin. Mention: <@sato>. Put a space after URLs.
Global: -w WORKSPACE, --json (far longer; only for programs)
";

const READ: &str = "\
read TARGET... [-n 20] [--before X] [--after X] [--full]
Oldest first. Each message starts with its handle; [me re3 :+1:*2] means yours, 3 replies, 2 reactions.
A message shows its thread; -n 1 shows only that message. Long texts are cut unless --full.
--after leaves out replies, edits and deletions of older messages.
  slka read general --after 2h
  slka read RiverStoneCloud -n 1 --full
";

const SEARCH: &str = "\
search WORDS... [-n 10] [-p PAGE] [-C N]
Newest first. New messages take about a minute to appear. For Japanese, search nouns, not verb endings.
-C adds up to N messages before and after each of the first 5 hits.
  slka search in:general from:@sato after:2026-12-01 deploy -C 2
";

const POST: &str = "\
post TARGET TEXT
Prints ok and the new handle. Quote TEXT; with $ or ` in it, use stdin:
  slka post general - <<'EOF'
  **Done** in $HOME, thanks <@sato>
  EOF
<@sato> and <!here> notify; @sato does not. Put -- before a TEXT that looks like an option.
Limit: 12,000 characters. After \"err unknown\", read before you post again.
";

const EDIT: &str = "\
edit MSG --sub OLD NEW | edit MSG TEXT
--sub keeps formatting. OLD must appear exactly once, inside text with one formatting; leave out ** and `.
TEXT replaces everything; attached files stay.
If the message changed since you read it, nothing happens and you get its new text and handle.
  slka edit RiverStoneCloud --sub '10 am' '11 am'
";

const DELETE: &str = "\
delete MSG...
Nothing is deleted if a message changed since you read it. Each message gets its own result line.
  slka delete RiverStoneCloud PaperBridgeSilver
";

const REACT: &str = "\
react MSG EMOJI [--remove]
EMOJI is a name without colons.
  slka react RiverStoneCloud white_check_mark
";

const DOWNLOAD: &str = "\
download FILE|MSG... [-o DIR] [--max 100MB]
FILE is an ID such as F0ABC1234 from [file F0ABC1234 a.png 1.2MB], or a file link. MSG saves all files of a message.
Prints one line per file: path, size, type. Saves to ~/.cache/slka/files, or to the folder -o names.
Saving the same file again replaces it. Nothing is deleted for you.
  slka download F0ABC1234
  slka download RiverStoneCloud -o .
";

const FIND: &str = "\
find TEXT
Lists IDs and names that contain TEXT. Use the ID when a name is not unique.
  slka find sato
";

const API: &str = "\
api METHOD [k=v...] | api METHOD --body JSON
Prints Slack's JSON unchanged. Values are sent as text; --body - reads stdin. Called once, so follow next_cursor yourself.
Exit 3 means the result is not certain.
  slka api conversations.members channel=C0123456789 limit=200 | jq -r '.members[]'
";

const AUTH: &str = "\
auth [--open] | auth --check | auth --remove [-w WORKSPACE]
Shows a link that creates your Slack app, then asks for its User OAuth Token (xoxp-...) without showing it.
Run it again to add a workspace or replace a token. --open opens the link in a browser.
  pbpaste | slka auth
";

pub fn about(command: &str) -> Option<&'static str> {
    Some(match command {
        "read" => READ,
        "search" => SEARCH,
        "post" => POST,
        "edit" => EDIT,
        "delete" => DELETE,
        "react" => REACT,
        "download" => DOWNLOAD,
        "find" => FIND,
        "api" => API,
        "auth" => AUTH,
        "help" => ALL,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::args::COMMANDS;

    #[test]
    fn every_command_has_help() {
        for command in COMMANDS {
            assert!(super::about(command).is_some(), "{command}");
            assert!(command == "help" || super::ALL.contains(&format!("\n{command} ")), "{command}");
        }
    }
}
