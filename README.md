# Helmr Core

**English** · [简体中文](./README.zh-CN.md)

Helmr Core provides Helmr’s background service and `helmr` CLI on macOS, Windows, and Linux. Each host manages its own agent sessions. Active and scheduled tasks keep running after you quit the desktop app.

[Desktop app](https://github.com/num-scope/helmr) · [Releases](https://github.com/num-scope/helmr-core/releases) · [CLI guide](https://helmr.wu-clan.cc/docs/en/cli/)

## Get started

The desktop package includes Core. Running `helmr` opens the app. With Core alone, it shows help.

To build Core separately, install [rustup](https://rustup.rs/), run `cargo build --release --locked` from the repository root, and add `target/release` to your `PATH`.

Set up Codex, Claude Code, [Antigravity CLI](https://antigravity.google/docs/ide/extensions/acp/) (`agy`), Grok, or Pi on the host that will run your tasks. Start the service and check which agents are available.

```sh
helmr daemon start
helmr status
helmr provider list
```

## Manage sessions

| Command | Purpose |
| --- | --- |
| `helmr session list` | List local sessions |
| `helmr session create codex .` | Create a Codex session in the current directory |
| `helmr session create claude .` | Create a Claude Code session in the current directory |
| `helmr provider models antigravity . --refresh` | Refresh the Antigravity model list and command cache |
| `helmr session create antigravity .` | Create an Antigravity session in the current directory |
| `helmr --host build-server session list` | List remote sessions using the SSH alias `build-server` |
| `helmr resources` | Inspect agent processes and memory usage |
| `helmr daemon restart` | Restart the session engine while keeping agents running |
| `helmr daemon stop-if-idle` | Stop the service only when idle |

**`helmr daemon stop` interrupts active tasks.** Use `helmr --help` for an overview and `helmr session send --help` for command details. Existing shortcuts such as `helmr sessions` and `helmr send` still work.

## Updates and data

Use `helmr version` to inspect local versions. For official builds, run `helmr update --check` to check for updates and `helmr update` to install a compatible Core. Update source builds and remote hosts separately.

- **macOS and Linux** — `~/.config/helmr`
- **Windows** — `%LOCALAPPDATA%\NumScope\Helmr`

To change the data directory, set `HELMR_HOME` to the same private, absolute path for the client and service. Keep secrets out of session logs and bot settings, which are stored in plain text.

[MIT license](./LICENSE)
