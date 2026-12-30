<p align="center">
  <img src="assets/banner.svg" alt="Dame: Spanish for give me. Picks up where it left off." width="100%">
</p>

<p align="center">
  <a href="https://github.com/ramavats/dame/actions/workflows/ci.yml"><img src="https://github.com/ramavats/dame/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI status"></a>
  <img src="https://img.shields.io/badge/Rust-1.90%2B-f2a541?logo=rust&logoColor=white" alt="Rust 1.90 or newer">
  <img src="https://img.shields.io/badge/tested%20on-Linux%20%7C%20Windows%20%7C%20macOS-4fb3a5" alt="Tested on Linux, Windows and macOS">
  <img src="https://img.shields.io/badge/unsafe%20code-forbidden-6c9be0" alt="Unsafe code is forbidden">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-97a3b0" alt="MIT license"></a>
  <img src="https://img.shields.io/badge/telemetry-none-d9737a" alt="No telemetry">
</p>

<p align="center">
  <b>Dame</b> <i>(DAH-meh)</i> is Spanish for “give me”, and its command is <code>dm</code>.<br>
  A fast download manager for the command line, and a Rust engine you can build on.<br>
  No account, no ads, no telemetry.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#usage">Usage</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#performance">Performance</a> ·
  <a href="#status">Status</a>
</p>

---

```console
$ dm get https://example.com/image.iso --sha256 9f86d081884c7d65…
image.iso            42%  1.9 GB / 4.6 GB  88.1 MB/s  0:30 left
^C
Paused at 1.9 GB. Continue with: dm resume 3fa1b2c4

$ dm resume 3fa1 --background
Continuing 3fa1b2c4  image.iso

$ dm list
3fa1b2c4  downloading       2.3 GB / 4.6 GB   50%   88.1 MB/s  image.iso
```

## Features

- **Works in the background.** Add a download, close the terminal, and check on it later from another one.
- **Resumes safely.** Partial data is reused only when the server proves the file is unchanged. Otherwise `dm` starts over and tells you why.
- **Survives crashes.** Kill it mid-download and it picks up from the last saved checkpoint.
- **Uses several connections** for large files, and falls back to one when the server can't handle it.
- **Retries sensibly.** Temporary failures back off and respect `Retry-After`. A 404 or a bad certificate fails at once.
- **Has a real queue**, with priorities, per-host limits and speed limits.
- **Never overwrites your files.** A second `report.pdf` becomes `report (1).pdf`.
- **Protects credentials.** Custom headers go to the system's credential store, or stay in memory if there is none. They are never written to the download database and are never sent to another site after a redirect.
- **Stays small.** About 30 MB of memory with twelve connections open.

## Install

Download `dm` for your system from the [latest release](https://github.com/ramavats/dame/releases/latest):

| System | File |
|---|---|
| Windows (x64) | [dm-windows-x64.zip](https://github.com/ramavats/dame/releases/latest/download/dm-windows-x64.zip) |
| macOS (Apple silicon) | [dm-macos-arm64.tar.gz](https://github.com/ramavats/dame/releases/latest/download/dm-macos-arm64.tar.gz) |
| macOS (Intel) | [dm-macos-x64.tar.gz](https://github.com/ramavats/dame/releases/latest/download/dm-macos-x64.tar.gz) |
| Linux (x64; Ubuntu 22.04, Debian 12 or newer) | [dm-linux-x64.tar.gz](https://github.com/ramavats/dame/releases/latest/download/dm-linux-x64.tar.gz) |

Unpack it and move `dm` to a folder on your `PATH`. Checksums are in `SHA256SUMS` on the release page.

The programs are not signed yet, so your system may warn you the first time:

- **Windows:** choose *More info*, then *Run anyway*.
- **macOS:** run `xattr -d com.apple.quarantine dm` in the folder where you unpacked it.

### From source

You need [Rust](https://rustup.rs) 1.90 or newer and a C compiler.

```sh
cargo install --locked --git https://github.com/ramavats/dame dame
```

Or build it from a clone:

```sh
git clone https://github.com/ramavats/dame
cd dame
cargo build --release        # creates target/release/dm
```

## Usage

```sh
dm get <url>                         # download now and show the progress
dm get <url> -d ~/Downloads -o name  # choose the folder and name
dm get <url> --sha256 <hash>         # finish only if the checksum matches
dm get <url> <url> <url>             # several at once

dm add <url>                         # download in the background
dm add <url> --priority high         # ahead of others that are waiting
dm add <url> --paused                # only remember it for later

dm list                              # everything, with progress and short IDs
dm show <id>                         # details of one download
dm pause <id>                        # or --all
dm resume <id>                       # continue after a pause or failure
dm resume <id> --background          # the same, without waiting for it
dm resume <id> --url <new link>      # when the old link has expired
dm cancel <id> --delete-partial      # stop and remove partial data
dm remove <id>                       # off the list; or --finished. Keeps files

dm status                            # is anything running in the background?
dm stop                              # stop everything, keeping the queue
dm run                               # continue the queue and show the progress
```

The first few characters of an ID are enough. Ctrl-C pauses the download that `dm get` or `dm resume` is showing. In `dm run` it works like `dm stop`. If you close the terminal instead, downloads carry on.

After a restart of the computer, `dm run` picks up where things stopped. So does the next download you start.

| Option | What it does | Default |
|---|---|---|
| `--segments <n>` | Connections per download | 4 |
| `--jobs <n>` | Downloads at once | 3 |
| `--per-host <n>` | Downloads at once from one host | 2 |
| `--retries <n>` | Retries in a row before giving up | 5 |
| `--limit <rate>` | Total speed, such as `500K` or `2.5M` | none |
| `--header-file <file>` | Extra request headers, one per line | |

The limits work with `get`, `resume` and `run`. They apply to everything that is running, until the background worker ends.
To limit a single download, use `dm limit <id> 500K`. It is remembered until you set it to `none`.

## How it works

```mermaid
flowchart LR
  CLI[dm] -->|private socket| W0[Background worker]
  W0 --> E[Engine]
  E --> Q[Queue<br>priorities, limits, retries]
  Q --> C1[Connection 1]
  Q --> C2[Connection 2]
  Q --> C3[Connection …]
  C1 & C2 & C3 --> W[Writer]
  W --> P[(Partial file)]
  W --> D[(SQLite<br>confirmed ranges)]
```

**One worker does the downloading.** `dm` starts it when it is needed and it ends 10 seconds after the last download. Commands reach it through a socket (a named pipe on Windows) that other users of the computer cannot use. It never listens on the network. If something goes wrong, `worker.log` in the data folder has the details.

**Data first, then the record.** Bytes are flushed to disk before the database says they exist. After a crash, anything unconfirmed is simply downloaded again.

**Every reply is checked.** Resuming needs a strong `ETag` or a trustworthy `Last-Modified`. A partial reply is used only if its position, size and version all match. `Accept-Ranges` is ignored, because servers get it wrong.

**Extra connections earn their place.** A download starts as one ordinary request. A second connection tests the server, and the rest open only if that works. When one finishes, it takes over half of the largest remaining piece.

**The last step is atomic.** Data lives in a `.part` file next to the destination and gets its real name only once it is complete and verified.

One of the tests runs 60 downloads against a server that drops connections, sends the wrong bytes and swaps the file partway through. Every result has to be exactly one version of the file.

## Performance

Measured with `cargo run --release -p benchmarks` on a 20-thread Linux machine (WSL2), downloading from a local server:

| | Time | Peak memory |
|---|---|---|
| Idle engine | | 11 MB |
| 1 GB file, 1 connection | 1.2 s | 19 MB |
| 1 GB file, 4 connections | 1.7 s | 22 MB |
| Five 200 MB files, 3 at once | 2.4 s | 29 MB |
| 100 MB, server limited to 25 MB/s per connection, 1 connection | 4.1 s | 11 MB |
| Same server, 4 connections | 1.1 s | 19 MB |

More connections help when the server limits each one. They don't help when your own line is the bottleneck. Times vary by a third or more between runs, because everything is flushed to disk.

## Status

The engine and command line work, and every change is tested on **Linux, Windows and macOS**. That includes killing `dm` mid-download, pressing Ctrl-C, and saving headers in each system's real credential store. This is an early release, so expect rough edges.

Known limits:

- The worker keeps the proxy settings of the terminal it was started from.
- Redirects from HTTPS to plain HTTP are refused.
- On Windows, very large files pause briefly at the start when several connections are used, because Windows fills the gaps with zeros. A 4 GB file paused for 1 to 3 seconds on an SSD. A hard disk will take longer; `--segments 1` avoids it.
- URLs are stored as given, so tokens in a query string end up in the local database.

Planned: a desktop app, browser extensions and mobile apps on the same engine.

## Development

```sh
cargo test
cargo clippy --all-targets
cargo run --release -p benchmarks    # about 20 seconds
```

| Folder | Contents |
|---|---|
| `crates/dame-core` | The engine |
| `crates/dame-worker` | The background worker, and the client to talk to it |
| `crates/test-server` | An HTTP server that misbehaves on request, for the tests |
| `apps/cli` | The `dm` command |
| `benchmarks` | Speed and memory measurements |

Found a server that `dm` handles badly? Please open an issue with the output of `dm -vv get <url>`. Remove any private URLs or tokens first.

## License

[MIT](LICENSE) © Rama Jha
