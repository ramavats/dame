# Changelog

## 0.2.0

Downloads can now run in the background, so you can close the terminal.

- **Downloads can run in the background.** `dm add` starts right away and continues after you close the terminal. Use `--paused` for the old behaviour of only remembering it.
- `dm list` shows live progress, speed, and why a download failed.
- New commands: `dm pause`, `dm status` and `dm stop`. `dm cancel` now works on running downloads.
- `dm resume --background` continues without waiting.
- Several `dm` commands can download at the same time.

Downloads saved by 0.1.0 carry over. If the computer restarts, `dm run` continues what was in progress.

### Which file to download

| System | File |
|---|---|
| Windows (x64) | `dm-windows-x64.zip` |
| macOS (Apple silicon) | `dm-macos-arm64.tar.gz` |
| macOS (Intel) | `dm-macos-x64.tar.gz` |
| Linux (x64; Ubuntu 22.04, Debian 12 or newer) | `dm-linux-x64.tar.gz` |

The programs are not signed yet, so Windows and macOS may warn you the first time. The [README](https://github.com/ramavats/dame#install) explains what to do.

## 0.1.0

The first release of Dame: a fast download manager for the command line. The command is `dm`.

```sh
dm get https://example.com/image.iso
```

- Resumes after a pause, a crash or a lost connection, but only if the server's file is unchanged.
- Uses up to 4 connections for large files.
- Runs a queue with priorities, limits per host and speed limits.
- Retries temporary failures and checks SHA-256 checksums.
- Keeps login headers in the system's credential store.
- Never overwrites your files.

### Which file to download

| System | File |
|---|---|
| Windows (x64) | `dm-windows-x64.zip` |
| macOS (Apple silicon) | `dm-macos-arm64.tar.gz` |
| macOS (Intel) | `dm-macos-x64.tar.gz` |
| Linux (x64; Ubuntu 22.04, Debian 12 or newer) | `dm-linux-x64.tar.gz` |

The programs are not signed yet, so Windows and macOS may warn you the first time. The [README](https://github.com/ramavats/dame#install) explains what to do.

### Known limits

- Only one `dm` can transfer at a time.
- Downloads stop when you close the terminal. `dm run` continues queued ones, and `dm resume` continues a single one.
- On Windows, very large files pause briefly at the start when several connections are used.
