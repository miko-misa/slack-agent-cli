# Contributing

Issues and pull requests are welcome in English or Japanese.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked        # uses a fake Slack; needs no token
scripts/check-secrets.sh
```

[docs/DESIGN.md](docs/DESIGN.md) (Japanese) explains why things are the way they
are. Change it together with the behavior it describes.

## Ground rules

- **Never commit or paste a real token.** This covers code, tests, fixtures,
  logs, issues and screenshots. Run `scripts/check-secrets.sh` before you push;
  CI runs the same check.
- **Use synthetic data.** Do not include real messages, names, or workspace,
  channel and user IDs.
- **Official authentication only.** Changes that extract `xoxc-` / `xoxd-`
  session tokens will not be accepted.
- **Keep it small.** Explain why a new dependency, option or command is worth its
  size. Claims about token savings or speed need a measurement that others can
  reproduce.

If a token is exposed, revoke it in your Slack app settings first, then clean up.
Removing it from Git history does not make it safe again.

By contributing, you agree that your work is licensed under the [MIT License](LICENSE).
