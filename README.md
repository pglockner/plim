<div align="center">

# plim

**A minimal, single-purpose command-line audio player in pure Rust.**
Play local audio like `mpv` — with no FFmpeg, no TUI, and no background daemon.

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-pure%20codec%20stack-orange.svg)](#supported-formats)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg)](#installation)

<br/>

<img src="assets/demo.svg" alt="plim inline terminal playback demo" width="760"/>

</div>

---

## Why `plim`?

- **Purpose-built to just play files:** There are plenty of command-line music players, but very few built strictly to play a file or list of files—no music library database, no TUI/GUI chrome, no visualizers, and no background daemon by design.
- **Consistent interface across platforms:** The same single binary, CLI flags, inline output, and keybindings across macOS, Linux, and Windows (unlike OS-specific tools like `afplay` or `aplay`).
- **Clean inline output, never a TUI:** Never enters the alternate screen buffer or hijacks scrollback. Choose between full `mpv`-style output, `--minimal` (`-q`), or single-line `--super-minimal` (`-Q`).
- **Single self-contained binary:** 100% pure-Rust decoding (`symphonia` + `symphonia-opus`) with **zero FFmpeg, GStreamer, VLC, or external C codec libraries**.
- **Native album art:** Inline terminal graphics for Kitty, Ghostty, iTerm2, WezTerm, Konsole, and Sixel terminals—or a lightweight draggable borderless window via `--cover=window` (CPU-rendered, zero GPU stack).
- **Real terminal ergonomics:** `mpv`-style keybindings, dismissable `?` inline help without interrupting playback, dynamic `Title / Artist / %` titlebar, and native Unix background playback (`&` and `Ctrl+Z` → `bg`/`fg`).

## Installation

### Prerequisites

- **macOS:** None (uses CoreAudio).
- **Linux:** ALSA development headers (`libasound2-dev` on Debian/Ubuntu, `alsa-lib-devel` on Fedora). Routes transparently through PipeWire/PulseAudio at runtime.
- **Windows:** None (uses WASAPI).

### Build from source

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
plim --start 1:30 --volume 85 track.opus
plim --cover=window album_dir/
plim -q album_dir/                # minimal output
plim -Q album_dir/                # single-line output
plim track.flac &                 # background playback (`fg` to re-attach)
```

Directories are scanned recursively and played in natural order (`2 - Track.flac` before `10 - Track.flac`).

### Output Modes

- **Default:** Inline cover art (when supported), a stylized italic title line (`♪  Title — Artist`), `mpv`-style codec/image/AO lines, full-width single-column `File tags:`, and a live `A: HH:MM:SS / HH:MM:SS (X%)` progress line. Uses subtle theme-native ANSI styling (automatically disabled when `NO_COLOR` is set or stdout is not a TTY).
- **Minimal (`-q`, `--minimal`, `--quiet`):** Stylized title line (`♪  Title — Artist`) plus the live progress line (suppresses tags, codec/AO info, and inline terminal cover art).
- **Super-minimal (`-Q`, `--super-minimal`, `--single-line`):** One single line updated in place across the entire session (`▶ Artist - Title [1/8]  00:00:11 / 00:04:32 (4%)`).

### CLI Flags

| Flag | Description |
| --- | --- |
| `--cover <terminal\|window\|none>` | Cover art display mode (default: `terminal`) |
| `--no-cover` | Disable cover art (shorthand for `--cover=none`) |
| `-q`, `--minimal`, `--quiet` | Minimal output (track header + progress line only) |
| `-Q`, `--super-minimal`, `--single-line` | Single-line in-place output across the entire session |
| `--shuffle` | Shuffle the playback queue |
| `--loop` | Loop playback at the end of the queue |
| `--volume <0-150>` | Initial playback volume percentage (default: `100`) |
| `--start <seconds\|MM:SS\|HH:MM:SS>` | Start playback at a given timestamp |

## Keyboard Controls

Works identically whether your terminal or the `--cover=window` cover window has focus:

| Key | Action |
| --- | --- |
| `Space` / `p` | Pause / resume |
| `←` / `→` | Seek `-5s` / `+5s` |
| `↓` / `↑` | Seek `-60s` / `+60s` |
| `9` / `0` or `-` / `+` | Volume down / up (`0–150%`) |
| `m` | Toggle mute |
| `<` | Previous track |
| `>` / `Enter` | Next track |
| `?` | Toggle dismissable inline keybindings help without interrupting playback |
| `Ctrl+Z` | Suspend cleanly (`bg` continues playing in background; `fg` re-attaches controls) |
| `q` / `Esc` / `Ctrl+C` | Quit cleanly (`Esc` dismisses `?` help first if open) |

The terminal titlebar (and `--cover=window` titlebar) displays `Title / Artist / XX%` for the active track and restores your previous terminal title on exit or suspend.

## Supported Formats

Decoded in 100% pure Rust (with automatic FFT resampling when the track sample rate differs from your audio device):

- **Codecs:** MP3 (MP1/MP2/MP3), FLAC, Vorbis, Opus, AAC, ALAC, PCM, ADPCM
- **Containers:** MP3, FLAC, Ogg/Opus, MP4/M4A, WAV, AIFF, Matroska/WebM (MKV/MKA/WebM), CAF
- **Metadata & Artwork:** ID3v1/v2, Vorbis Comments, APE, MP4 atoms, embedded `Visual` frames, and directory fallback (`cover.*` / `folder.*`)

## License

`plim` is licensed under the [MIT License](LICENSE).

Audio decoding uses [Symphonia](https://github.com/pdeljanov/Symphonia) and [symphonia-opus](https://crates.io/crates/symphonia-opus), which are licensed under the Mozilla Public License 2.0 (MPL-2.0). Source code for those unmodified dependencies is available from their upstream repositories and crates.io.
