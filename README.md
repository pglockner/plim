<div align="center">

# plim

**P**lay **L**ocal **I**nline **M**usic — a minimal, single-purpose command-line audio player in pure Rust.  
Play local audio like `mpv` — with no FFmpeg, no TUI, and no background daemon.

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-pure%20codec%20stack-orange.svg)](#supported-formats)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg)](#installation)

<br/>

<a href="https://jukenzie.com/plim/"><img src="assets/video.png" alt="Watch a 29-second video with sound: plim plays a song in the terminal, opens its key help and switches to its smaller views" width="760"/></a>

</div>

---

## Why `plim`?

- **Purpose-built to just play files:** There are plenty of command-line music players, but very few built strictly to play a file or list of files—no music library database, no TUI/GUI chrome, no visualizers, and no background daemon by design.
- **Consistent interface across platforms:** The same single binary, CLI flags, inline output, and keybindings across macOS, Linux, and Windows (unlike OS-specific tools like `afplay` or `aplay`). `Ctrl+Z`, `plim ctl` and `--ipc` are macOS and Linux only; `--stdio-ipc` works everywhere.
- **Clean inline output, never a TUI:** Never enters the alternate screen buffer or hijacks scrollback. Choose between full `mpv`-style output, `--minimal` (`-q`), or single-line `--super-minimal` (`-Q`).
- **Gapless playback:** Tracks that run into each other play without a break, as long as the audio output can stay open. It is opened anew for a track with another sample rate, for example, with a short pause.
- **Single self-contained binary:** 100% pure-Rust decoding (`symphonia` + `symphonia-opus`) with **zero FFmpeg, GStreamer, VLC, or external C codec libraries**.
- **Native album art:** Inline terminal graphics for Kitty, Ghostty, Rex, iTerm2, WezTerm, Konsole, and Sixel terminals (others via `--graphics`)—or a lightweight draggable borderless window via `--cover=window` (CPU-rendered, zero GPU stack).
- **Real terminal ergonomics:** `mpv`-style keybindings, dismissable `?` inline help without interrupting playback, dynamic `▶ Artist - Title (XX%)` titlebar, and native Unix background playback (`&` and `Ctrl+Z` → `bg`/`fg`).
- **Scriptable & agent-friendly control API:** Built-in local JSON IPC (`plim ctl`) and `--stdio-ipc` let shell scripts, status bars, wrappers, and AI agent sessions inspect playback, control volume/seeking, and mutate queues—strictly local-only, remote-host aware, and still with no background daemon.

## Why not FFmpeg?

plim decodes with [Symphonia](https://github.com/pdeljanov/Symphonia), which is compiled into the binary. FFmpeg would be a large C library to install or ship alongside it.

- **Nothing to install:** One small file per platform. FFmpeg would mean either a system install (Homebrew, apt, DLLs on Windows) or tens of megabytes of bundled libraries kept in step with each other.
- **Plain Rust builds:** Building plim needs only `cargo` (plus ALSA headers on Linux). FFmpeg bindings need FFmpeg's headers, `pkg-config` and usually `clang` on every build machine.
- **Licensing that fits MIT:** Symphonia's MPL-2.0 applies file by file, so plim stays MIT. FFmpeg is LGPL (GPL in builds with some codecs), and linking it statically brings relinking obligations or makes the whole binary GPL.
- **Memory-safe parsing:** A player reads whatever file it is given. Symphonia is 100% safe Rust, so a malformed file gives an error rather than memory corruption, while FFmpeg's C demuxers and decoders have a long record of memory-safety CVEs.
- **Fast startup:** Only the codecs plim uses are built in, so `--info` answers quickly enough for an fzf preview pane.

The trade-off is coverage: plim plays the formats under [Supported Formats](#supported-formats), not everything FFmpeg opens. AAC, for example, is the AAC-LC profile only (no HE-AAC).

## Installation

### Homebrew (macOS and Linux)

```bash
brew install pglockner/tap/plim
```

### Arch Linux (AUR)

The [`plim-bin`](https://aur.archlinux.org/packages/plim-bin) package is maintained by the community and installs the prebuilt binary. With an AUR helper such as `yay` or `paru`:

```bash
yay -S plim-bin
```

### winget (Windows)

```powershell
winget install plim
```

Windows may block plim on PCs with Smart App Control turned on, because it isn't signed yet. The same goes for the prebuilt Windows binary below.

### Prebuilt binaries

Download a release archive for macOS (Apple Silicon / Intel), Linux (`x86_64` / `aarch64`), or Windows (`x86_64`) from [GitHub Releases](https://github.com/pglockner/plim/releases).

The Linux binaries run on Ubuntu 22.04, Debian 12, and newer (glibc 2.35 or later), with the ALSA library installed (`libasound2`, or `libasound2t64` on newer releases).

### Cargo

```bash
cargo install plim
```

This compiles plim with the current stable Rust (1.88 or newer if you add `--locked`) and:

- **macOS:** Nothing else (uses CoreAudio).
- **Linux:** A C linker, `pkg-config`, and the ALSA headers: `sudo apt install build-essential pkg-config libasound2-dev` on Debian/Ubuntu, `sudo dnf install gcc pkgconf-pkg-config alsa-lib-devel` on Fedora. Routes transparently through PipeWire/PulseAudio at runtime.
- **Windows:** Nothing else (uses WASAPI).

### Build from source

This needs the same tools as `cargo install plim`.

```bash
git clone https://github.com/pglockner/plim.git
cd plim
cargo build --release
# Binary is at target/release/plim
```

Or install directly into `~/.cargo/bin`:

```bash
cargo install --path .
```

To build a smaller headless binary without the optional cover-art window (`winit`/`softbuffer`):

```bash
cargo build --release --no-default-features
```

## Usage

```bash
plim track.mp3
plim *.flac
plim album_dir/
plim --shuffle --loop ~/Music/playlist/
plim --start=1:30 --volume=85 track.opus
plim --cover=window album_dir/
plim -q album_dir/                # minimal output
plim -Q album_dir/                # single-line output
plim track.flac &                 # background playback (`fg` to re-attach)
plim --info album_dir/            # print each file's tags and format, then exit
```

Directories are scanned recursively and played in natural order (`2 - Track.flac` before `10 - Track.flac`).

### Output Modes

- **Default:** Inline cover art (when supported), a stylized italic title line (`♪  Artist - Title`), `mpv`-style codec/image/AO lines, full-width single-column `File tags:`, and a live `A: HH:MM:SS / HH:MM:SS (X%)` progress line. Uses subtle theme-native ANSI styling (automatically disabled when `NO_COLOR` is set or stdout is not a TTY).
- **Minimal (`-q`, `--minimal`, `--quiet`):** Stylized title line (`♪  Artist - Title`), optional dim `Album (Date)` line when present, and the live progress line (suppresses codec/AO specs, full tag list, and inline terminal cover art).
- **Super-minimal (`-Q`, `--super-minimal`, `--single-line`):** One compact line per track updated in place (`▶ Artist - Title [1/8]  00:00:11 / 00:04:32 (4%)`).

### CLI Flags

| Flag | Description |
| --- | --- |
| `--cover <terminal\|window\|none>` | Cover art display mode (default: `terminal`) |
| `--no-cover` | Disable cover art (shorthand for `--cover=none`) |
| `--graphics <auto\|probe\|kitty\|iterm2\|sixel>` | Image protocol for inline cover art (default: `auto`; see below) |
| `-q`, `--minimal`, `--quiet` | Minimal output (track header + progress line only) |
| `-Q`, `--super-minimal`, `--single-line` | One compact line per track updated in place |
| `--shuffle` | Shuffle the playback queue |
| `--loop` | Loop playback at the end of the queue |
| `--volume <0-150>` | Initial playback volume percentage (default: `100`) |
| `--start <seconds\|MM:SS\|HH:MM:SS>` | Start playback at a given timestamp |
| `--ipc <PATH>` | Bind an explicit local Unix socket path for JSON IPC |
| `--no-ipc` | Disable the default per-PID local IPC socket |
| `--stdio-ipc` | Read JSON-lines commands on stdin and write JSON responses on stdout |
| `--info` | Print each file's title line, cover, codec, duration, and tags as plain text, then exit without playing |

`--info` touches no audio device, keyboard, window title, or socket and draws no cover art; files are separated by a blank line, with no escape codes when stdout is not a terminal. A file that can't be read gets one `plim:` line on stderr naming it, the others are still printed, and plim exits with status 1. Playback flags are rejected alongside it.

### Inline Cover Art

By default (`--graphics=auto`), plim recognizes these terminals from their environment variables:

- **Kitty graphics:** Kitty, Ghostty, Rex, and Konsole 22.04+
- **iTerm2 images:** iTerm2, WezTerm, mintty, Tabby, and Rio
- **Sixel:** foot, mlterm, yaft, Contour, Black Box, and any `TERM` containing `sixel`

Elsewhere, including over `ssh` (which doesn't pass those variables on), name the protocol with `--graphics=kitty`, `--graphics=iterm2`, or `--graphics=sixel`. Or, on macOS and Linux, use `--graphics=probe` to let plim ask the terminal: this adds up to half a second at startup and can briefly show stray text in a terminal that doesn't understand the query. macOS Terminal.app can't show inline images; use `--cover=window` there.

## Keyboard Controls

The same keys work whether your terminal or the `--cover=window` cover window has focus, except `Ctrl+Z` (terminal only, macOS and Linux):

| Key | Action |
| --- | --- |
| `Space` / `p` | Pause / resume |
| `←` / `→` | Seek `-5s` / `+5s` |
| `↓` / `↑` | Seek `-60s` / `+60s` |
| `9` / `0` or `-` / `+` | Volume down / up (`0–150%`) |
| `m` | Toggle mute |
| `<` / `,` | Previous track |
| `>` / `.` / `Enter` | Next track |
| `v` | Cycle view mode (`normal` → `minimal` → `single-line`) |
| `?` | Toggle dismissable inline keybindings help without interrupting playback |
| `Ctrl+Z` | Suspend cleanly (`bg` continues playing in background; `fg` re-attaches controls) |
| `q` / `Esc` / `Ctrl+C` | Quit cleanly (`Esc` dismisses `?` help first if open) |

The terminal titlebar (and `--cover=window` titlebar) displays `▶ Artist - Title [1/8] (XX%)` (or `⏸` when paused) for the active track and restores your previous terminal title on exit or suspend.

The cover window goes away during tracks without cover art. On macOS it opens in front of your other windows and leaves the keyboard with your terminal. On Linux its Wayland app ID and X11 class are `plim`, so window manager rules can match it.

## Supported Formats

Decoded in 100% pure Rust (with automatic FFT resampling when the track sample rate differs from your audio device):

- **Codecs:** MP3 (MP1/MP2/MP3), FLAC, Vorbis, Opus, AAC, ALAC, PCM, ADPCM
- **Containers:** MP3, FLAC, Ogg/Opus, MP4/M4A, WAV, AIFF, Matroska/WebM (MKV/MKA/WebM), CAF
- **Metadata & Artwork:** ID3v1/v2, Vorbis Comments, APE, MP4 atoms, embedded `Visual` frames, and directory fallback (`cover.*` / `folder.*` / `front.*` / `album.*`)

## Control API (`plim ctl`, JSON IPC & `--stdio-ipc`)

`plim` can be controlled cleanly from shell scripts, UI wrappers, or AI agent sessions—still with **no background daemon** (the socket lives only while `plim` is running and is unlinked automatically on exit).

### CLI Control (`plim ctl`)

On macOS and Linux, every `plim` instance listens on a user-private per-PID Unix socket (`0600` socket in a `0700` dir: `$XDG_RUNTIME_DIR/plim/` if that variable is set, else `$TMPDIR/plim/`, else `/tmp/plim-<uid>/`). Multiple concurrent instances never collide, stale sockets are pruned automatically, and `--no-ipc` disables IPC completely. If that dir is not private, `plim` says so in one line and plays without a socket.

```bash
plim album/ &                 # start playing in the background
plim ctl list                 # list instances on default sockets (JSON)
plim ctl status               # inspect track, position, volume, audio device & ssh_session
plim ctl pause                # pause playback (also: resume, toggle, stop)
plim ctl seek +30             # relative (+30, -15, +1:00) or absolute (90, 1:30)
plim ctl volume 80            # set (0-150) or adjust (+10, -10)
plim ctl mute                 # toggle mute (or: mute on / mute off)
plim ctl next                 # next track (also: prev, jump <index>, 0-based)
plim ctl queue                # list current queue as JSON
plim ctl append bonus.flac    # append local files/dirs to the live queue
plim ctl load other_album/    # replace the queue and start playing immediately
```

Use `--pid=<PID>` or `--socket=<PATH>` to target a specific instance when multiple `plim` processes are running; an instance started with `--ipc=<PATH>` is reached only with `--socket`. The `--ipc` socket's directory must already be private (`0700`, yours, not a symlink).

### Embedded Child-Process Mode (`--stdio-ipc`)

For parent applications or MCP servers on **macOS, Linux, or Windows**, launch `plim --stdio-ipc <INPUT>` to send newline-delimited JSON commands on `stdin` and read JSON responses on `stdout` without touching socket files:

```json
{"cmd": "status"}
{"cmd": "seek", "delta": 15}
{"cmd": "volume", "set": 80}
{"cmd": "append", "paths": ["/path/to/track.flac"]}
{"cmd": "load", "paths": ["/path/to/album/"]}
{"cmd": "stop"}
```

### Security & Remote-Playback Awareness

- **Strictly local-only:** Never binds a TCP port. Unix sockets are created `0600` inside a verified `0700` user-owned directory (symlinks rejected), request lines are capped at 64 KiB, concurrent clients are capped at 16, and `append`/`load` accept local filesystem paths only (no URLs).
- **Remote-host visibility:** `status` includes `pid`, `hostname`, `audio_backend` and `audio_device` (both empty until the audio device opens), and `ssh_session` so wrappers and AI agents know which machine and output device will actually play audio. If intentional remote control is desired, forward the Unix socket over SSH (`ssh -L`).

## License

`plim` is licensed under the [MIT License](LICENSE).

Audio decoding uses [Symphonia](https://github.com/pdeljanov/Symphonia) and [symphonia-opus](https://crates.io/crates/symphonia-opus), which are licensed under the Mozilla Public License 2.0 (MPL-2.0). Source code for those unmodified dependencies is available from their upstream repositories and crates.io.
