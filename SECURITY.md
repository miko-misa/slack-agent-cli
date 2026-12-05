# Security policy

## Reporting a vulnerability

Please do not open a public issue. Use **Security → Report a vulnerability** on
this repository's GitHub page to send a private report. Do not include real
tokens or message content.

No version has been released yet. After the first release, only the latest
version will receive security fixes.

## What matters most here

The CLI holds a Slack user token, which grants whatever its scopes allow in
your name. Reports about the following are especially welcome:

- a token reaching output, logs, error messages, process arguments, or any host
  other than Slack
- token or state files readable by other users on the same machine
- a write (edit, delete, post) reaching a different message or workspace than
  the one the caller specified
- message content that can forge the structure of the CLI's output
