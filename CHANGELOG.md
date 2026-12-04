# Changelog

## Unreleased

- Fixed crafted tags and file names reaching the terminal: escape sequences and control characters are now stripped before anything is printed, so `TERM=dumb` output stays escape-free.
- Fixed SIGTERM, SIGHUP, an external SIGINT, or a panic in the decoder leaving the terminal in raw mode, the socket behind, or the process hung: each now stops playback cleanly and exits with the conventional code.
- Fixed `--ipc <PATH>` and `plim ctl` deleting a regular file at the socket path: only stale sockets are removed. Every socket directory, including an `--ipc` path's parent, must now be private (`0700`, yours, not a symlink); plim refuses instead of loosening, chmod-ing, or silently falling back, and says so in one line when the default socket is off.
- Fixed `--stdio-ipc` stopping after one oversized or non-UTF-8 line and ignoring stdin closing: it now replies with an error, keeps reading, and stops the player at end of input.
- Added a one-line message naming the file and the reason when a track is skipped or ends early, rejected sample rates above 768 kHz before allocating, and stopped `--loop` from spinning when no track in the queue plays.
- `Esc` and `?` in the cover window now behave as in the terminal; security reports now go through GitHub private vulnerability reporting; Rust 1.88 is the declared minimum.

## 0.2 (2026-12-03)

- Added local JSON IPC (`plim ctl`) over user-private per-PID Unix sockets (`0700` dir, `0600` socket) and cross-platform `--stdio-ipc` mode for controlling playback, inspecting status/device/SSH context, and mutating queues (`append`, `load`, `jump`) without a background daemon.
- Added live view cycling (`v`) between normal, minimal (`-q`), and single-line (`-Q`) modes, consistent track/view dividers, and standardized `Artist - Title` display with an optional `Album (Date)` line in minimal mode.
- Added `,` and `.` track navigation mirroring `<` and `>`, plus synchronized `▶`/`⏸ Artist - Title [idx/total] (XX%)` titlebar updates.
- Paused the underlying OS audio stream across `Ctrl+Z` suspend/resume and suppressed benign xrun/device-reroute warnings so backgrounding (`bg`) is silent.
- Added zero-escape `TERM=dumb` support using `\r` + space padding, inline plain-text `?` help, and `(not displayed)` cover-art indicators on non-graphics terminals.
- Fixed `Audio stream error` spam under WSL2, where older ALSA PulseAudio plugins return EIO in a tight retry loop: each distinct stream error is now printed once per stream, up to 8 messages.

## 0.1 (2026-12-03)

- Initial release of `plim` (Play Local Inline Music): a single-binary, pure-Rust command-line audio player using Symphonia + `symphonia-opus` (MP3, FLAC, Ogg/Vorbis, Opus, AAC/M4A, ALAC, WAV, AIFF, MKV/WebM) with `cpal` audio output and `rubato` FFT resampling.
- Added inline `mpv`-style output (no alternate screen or TUI), keyboard playback controls, dismissable `?` inline help, minimal (`-q`) and single-line (`-Q`) modes, and Unix background job control (`&` and `Ctrl+Z` → `bg`/`fg`).
- Added embedded and directory fallback (`cover.*`/`folder.*`) album art rendered inline via Kitty, iTerm2, and Sixel protocols, or in an optional borderless square window (`--cover=window`).
- Fixed ID3v1 30-byte tag truncation by prioritizing ID3v2 and other rich metadata formats over ID3v1, and added subtle theme-native ANSI styling with `NO_COLOR` fallback.
