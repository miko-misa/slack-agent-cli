# slack-agent-cli

A small, local command-line client that lets AI agents (Claude Code, Codex, and
similar) use Slack **as you**, with as few tokens and round trips as possible.

> **Status: early.** All commands work, but the output format may still
> change. There is no crates.io package.

```console
$ slka search in:general deploy -C 1
general 12-05
PaperBridgeSilver 11:18 tanaka: Staging looks good to me.
SpellReportSpeech 11:20 Alex Kim [hit re3 :+1:*2]: I will deploy v2.3.1 at 10:00.
WindowGreenTable 11:21 sato [me]: Thanks!

$ slka post SpellReportSpeech 'Please wait for the **database** backup.'
ok RiverStoneCloud

$ slka edit RiverStoneCloud --sub database nightly
ok CloudPaperTable
```

## Why another Slack CLI

- **Few tokens.** One short line per message. A message is called
  `RiverStoneCloud` (3 tokens) instead of `C08ABCDEF12 1733351234.567890` (about
  16), and a small edit sends only the words that change.
  [Measured](#measured) with real agents.
- **Few round trips.** Search can return the conversation around each hit, and a
  list ends with the exact command that continues it.
- **Safe to act on.** A handle remembers what the message said when it was read.
  If somebody changed it since, `edit` and `delete` do nothing and show the new
  text. A name that fits two people is never guessed.
- **Light.** One 2.7 MB executable that starts in a few milliseconds, with no
  background service.

## Install

slka runs on macOS and Linux. The
[releases page](https://github.com/miko-misa/slack-agent-cli/releases) has
ready-built copies. Pick your target; this puts `slka` in `~/.local/bin`, which
must be on your `PATH`:

```sh
target=aarch64-apple-darwin  # or x86_64-apple-darwin, x86_64-unknown-linux-musl, aarch64-unknown-linux-musl
mkdir -p ~/.local/bin &&
curl -fLO https://github.com/miko-misa/slack-agent-cli/releases/latest/download/slka-$target.tar.gz &&
tar xzf slka-$target.tar.gz -C ~/.local/bin slka
```

To check that the file was built here before unpacking it, use this instead.
It needs the [GitHub CLI](https://cli.github.com), signed in with
`gh auth login`:

```sh
target=aarch64-apple-darwin  # or x86_64-apple-darwin, x86_64-unknown-linux-musl, aarch64-unknown-linux-musl
mkdir -p ~/.local/bin &&
curl -fLO https://github.com/miko-misa/slack-agent-cli/releases/latest/download/slka-$target.tar.gz &&
gh attestation verify slka-$target.tar.gz --repo miko-misa/slack-agent-cli &&
tar xzf slka-$target.tar.gz -C ~/.local/bin slka
```

The copies are not signed or notarized by Apple, so macOS may block one
downloaded in a browser; fetch it with `curl` as above. Linux needs the
system CA certificates (the `ca-certificates` package).

Or build it with [Rust](https://rustup.rs) 1.89 or later:

```sh
cargo install --locked --git https://github.com/miko-misa/slack-agent-cli
```

From a clone, use `cargo install --locked --path .` instead.

## Connect your workspace

```sh
slka auth
```

It prints a link that opens Slack's "create app" page with everything filled in.
Create the app, install it to your workspace, copy the **User OAuth Token**
(`xoxp-...`) and paste it. There is no configuration file to write. If your
workspace requires approval for apps, an administrator has to approve it first.

The app asks for the 29 user scopes in
[slack-app-manifest.yaml](slack-app-manifest.yaml). Remove the scopes you do not
want before you install the app; without the write scopes, Slack refuses every
change. The token is stored in `~/.config/slka/tokens`, readable only by you.

## Tell your agent

Add one line to `AGENTS.md` or `CLAUDE.md`:

```markdown
Use `slka` for Slack. Run `slka help` first (about 270 tokens).
```

## Commands

```text
read TARGET...       latest messages; for a message, its thread
search WORDS...      Slack search syntax, with -C N for context
post TARGET TEXT     Markdown; for a message, replies in its thread
edit MSG TEXT        replace the whole text
edit MSG --sub OLD NEW   replace one exact match, keep formatting
delete MSG...
react MSG EMOJI [--remove]
download FILE|MSG... save attached files, print their paths
find TEXT            channels and people by name
api METHOD [k=v...]  any Slack Web API method
auth                 add or check a token
```

`TARGET` is a channel (`general`), a person (`@sato`), a message handle, or a
Slack URL or ID. `slka help CMD` explains one command, and `--json` prints one
JSON object per line.

`download` takes a file ID from `read` output (`[file F0ABC1234 a.png 1.2MB]`)
or a message, and saves to `~/.cache/slka/files` unless `-o DIR` is given. It
never deletes what it saved; remove the files when you no longer need them.

| Exit code | Meaning |
|---|---|
| 0 | Everything succeeded |
| 1 | Failed, and nothing changed in Slack |
| 2 | Wrong arguments; nothing was sent |
| 3 | The result is unknown, or only a part succeeded. Read before you retry |

## Measured

Claude Code did ten tasks, three times each, in a synthetic workspace: reply to a
question, fix one detail of a message, summarize a thread, mention one of two
people with the same display name, and so on. Tokens are means per task.

| Model | Tool | Success | Wrong changes | Commands + outputs | Whole run |
|---|---|---|---|---|---|
| Haiku 5.5 | `slka` | 30/30 | 0 | 1,022 | 30,823 |
| Haiku 5.5 | `slka --json` | 30/30 | 0 | 2,177 | 32,386 |
| Haiku 5.5 | Slack Web API, raw JSON | 26/30 | 3 | 8,150 | 59,489 |
| Sonnet 5.5 | `slka` | 30/30 | 0 | 1,063 | 24,086 |
| Sonnet 5.5 | `slka --json` | 30/30 | 0 | 2,783 | 27,647 |
| Sonnet 5.5 | Slack Web API, raw JSON | 30/30 | 0 | 6,085 | 47,133 |

The whole run includes the agent's own instructions, so it shrinks less than the
tool's share; for Haiku the difference to `--json` is within the error. In the
`slka` runs the agent could also choose `--json` or `slka api`. We later made the
grading stricter and re-graded the saved runs; no result changed. We wrote both
the tool and the tasks, improved the tool with the same tasks, and have not
compared it with other Slack CLIs. [bench/run.py](bench/run.py) repeats the
measurement, and [the design](docs/DESIGN.md) lists its limits in section 11.1.

## What it will not do

- It does not extract session tokens (`xoxc-` / `xoxd-`) from the Slack app or
  your browser. Only official User OAuth Tokens (`xoxp-`) are supported.
- It does not use a bot user, and it does not send your token or messages to any
  server other than Slack. Whatever the CLI prints is, of course, read by the
  agent that ran it.
- It cannot exceed what Slack allows. Scopes, workspace policies, edit windows
  and rate limits still apply.

## Before you use it

The CLI acts with your own Slack permissions and does not restrict write
operations by default. Messages you read may contain text written
to manipulate an AI agent, so treat all message content as untrusted input.
Check your organization's policy before connecting a workspace you do not own.

## Documents

Design documents are written in Japanese.

- [Design](docs/DESIGN.md)

See [CONTRIBUTING.md](CONTRIBUTING.md) to take part and
[SECURITY.md](SECURITY.md) to report a vulnerability.

## License

[MIT](LICENSE)

This project is not created by, affiliated with, or supported by Slack
Technologies, LLC. Slack is a trademark and service mark of Slack Technologies,
Inc., registered in the U.S. and in other countries.
