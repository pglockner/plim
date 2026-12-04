# plim

Play Local Inline Music — a minimal command-line audio player in pure Rust: playback plus local remote control.

## Design Invariants

- **Playback plus local remote control only:** The control API (`plim ctl`, `--ipc`, `--stdio-ipc`) is in scope. No music library database, no background daemon, no recorder, no transcoder, no visualizers.
- **No TUI / no alternate screen:** All terminal output is clean, inline text that preserves scrollback. Terminal raw mode is restored on `Ctrl+Z` and on every exit (normal, `Ctrl+C`, SIGINT/SIGTERM/SIGHUP, or a panic in any thread), and every exit removes the socket. `TERM=dumb` must emit zero `\x1b` escape bytes, and text from files (tags, names) is sanitized before it is printed.
- **Pure-Rust codecs only:** Decoding uses `symphonia` + `symphonia-opus` with no FFmpeg, GStreamer, VLC, or external C codec libraries.
- **Consistent cross-platform UX:** Same CLI flags, output modes, and keybindings across macOS, Linux, and Windows.
- **Local-only IPC:** Never bind TCP ports. Per-PID Unix sockets live in a verified `0700` user-owned runtime dir (`0600` socket perms, symlinks rejected, 64 KiB line limit, local paths only). Every socket dir, including the parent of an `--ipc` path, must already pass that check: plim refuses rather than chmods it or falls back elsewhere, and only ever deletes a stale socket, never another file.

## Module Layout

- `src/cli.rs` — CLI arguments (`clap`), `plim ctl` subcommands, natural-sorted directory/glob expansion, `Playlist` queue navigation and mutation.
- `src/decoder.rs` — Symphonia 0.6 + `symphonia-opus` probing, decoding to interleaved `f32`, ID3v2-over-ID3v1 tag priority, embedded `Visual` extraction, accurate seeking.
- `src/audio.rs` — `cpal` audio output (CoreAudio / ALSA / WASAPI), `rubato` FFT resampling when rates differ, channel remapping, lock-free `rtrb` ring buffer, smooth software gain (0–150%) and mute.
- `src/ui.rs` — Raw-mode `TerminalGuard` + panic hook, Unix job control (`&` and `Ctrl+Z` → `bg`/`fg`), normal/minimal/single-line formatters, titlebar OSC 0, dismissable `?` inline help (and plain `TERM=dumb` fallback).
- `src/cover/` — Embedded + directory (`cover.*`/`folder.*`/`front.*`/`album.*`) cover loader, Kitty/iTerm2/Sixel terminal emitters, optional `cover-window` feature (`winit` + `softbuffer` borderless square window).
- `src/ipc.rs` — Per-PID local Unix socket server, `plim ctl` discovery/client with stale-socket pruning, and cross-platform `--stdio-ipc` JSON-lines loop.
- `src/main.rs` — Playback queue coordinator, decoder worker loop, and main-thread window event loop (when `--cover=window` is active).

## Common Commands

```bash
cargo test                                # unit & IPC tests (default features)
cargo test --no-default-features          # pure-CLI build without cover-window
cargo fmt --check                         # formatting check (also enforced in CI)
cargo clippy --all-targets -- -D warnings # lint check (also enforced in CI)
cargo build --release                     # stripped release binary at target/release/plim
```

## Releases

- Update `CHANGELOG.md` (grouped by minor version `## X.Y`; `.changelog-ignore` lists commit-subject regexes that the owner's external changelog generator leaves out, and nothing in this repo reads it) before tagging minor or major releases.
- Tagging `vX.Y.Z` triggers `.github/workflows/release.yml`, which builds cross-platform release archives (macOS Apple Silicon & Intel, Linux x86_64 & ARM64, Windows x86_64) plus `SHA256SUMS.txt`, extracts the matching `## X.Y` section from `CHANGELOG.md` for release notes, and publishes everything in a single `gh release create` call (compatible with immutable releases).
- Public `main` branch protection expects CI checks (`lint`, `test (macos-latest)`, `test (ubuntu-24.04)`, `test (windows-latest)`) via PR (`gh pr create` + `gh pr merge --squash`).
