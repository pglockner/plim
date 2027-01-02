# Changelog

## 0.6.0 (2027-01-02)

### Added

- Gapless playback: an album whose tracks run into each other plays without a break. The audio output stays open from one track to the next where it can; a track with another sample rate, for example, still opens it anew, with a short pause. The silence that AAC and Opus encoders add to a file is left out where the file says how much there is (not for Opus in Matroska or WebM), and no longer counts in the track's length and position.

### Changed

- The prebuilt macOS binaries are signed with a Developer ID and notarized by Apple, so one downloaded in a browser runs without first removing its quarantine attribute with `xattr`. The first start needs an internet connection, for macOS to ask Apple about it.

## 0.5.4 (2026-12-26)

### Fixes

- On macOS, keys work when standard input is `/dev/tty`, as with `find . -name '*.flac' -print0 | xargs -0 -o plim` or `plim song.flac </dev/tty`. Every key was ignored there, `Ctrl+C` included, and one processor core ran at full load. `--graphics=probe` now hears the terminal's answer there too.
- On macOS and Linux, `Ctrl+Z` suspends the whole job plim is part of, so the shell prompt comes back when plim was started by `find -exec`, `xargs -o`, a pipeline such as `plim song.flac | tee log`, or a shell script. Stopping plim alone left the terminal seeming to hang.
- The prebuilt Windows `plim.exe` runs without Microsoft's Visual C++ runtime, which is now built into it. It needed `VCRUNTIME140.dll` before, which a fresh Windows PC may not have.

## 0.5.3 (2026-12-26)

### Changed

- The `?` key help groups similar keys into two columns: moving through the music on the left; sound, view, suspending, and quitting on the right. The volume keys share one line, and `?` is no longer listed because the line under the help already names it. No key does anything different.

### Fixes

- In a terminal exactly 57 columns wide, the lines above and below the `?` key help no longer lose their last character.

## 0.5.2 (2026-12-21)

### Added

- On Linux, the `--cover=window` window has the Wayland app ID and X11 class `plim`, so window manager rules can match it. It had none on Wayland before, and its title changes with every track.

### Fixes

- On Wayland, the `--cover=window` window now closes during a track without cover art and opens again for the next track with art. It used to stay up showing the previous track's cover, because Wayland can't hide a window.
- On macOS, the `--cover=window` window now opens in front of other windows, also when it comes back after a track without cover art, and the keyboard stays with the terminal. It used to open behind the terminal, or, depending on how plim was started, to take the keyboard from it.

## 0.5.1 (2026-12-11)

### Added

- `cargo install plim` installs plim from crates.io.

### Fixes

- The prebuilt Linux binaries run on Ubuntu 22.04, Debian 12, and other systems with glibc 2.35 or newer. They needed glibc 2.39 before.

## 0.5.0 (2026-12-06)

### Added

- `--info` prints each input's title line, embedded cover (kind and size, never drawn), codec, duration, and tags as plain text, then exits. It plays nothing and never touches the audio device, terminal mode, window title, or control socket. A file that can't be read gets one line on stderr while the others are still printed, and the exit status is 1. Playback flags are rejected alongside it.

## 0.4.0 (2026-12-05)

### Added

- `--graphics <auto|probe|kitty|iterm2|sixel>` chooses the image protocol for inline cover art. `auto` (the default) recognizes terminals from their environment variables, `probe` also asks an unrecognized terminal (macOS and Linux; up to half a second at startup), and `kitty`, `iterm2`, or `sixel` name the protocol, for example over `ssh`. `TERM=dumb` and piped output still get no images.
- Rex is recognized and shows inline cover art (Kitty graphics).

### Behavior changes

- Keys pressed with Alt are ignored instead of acting as the plain key (Alt+`-` no longer turns the volume down).

## 0.3.1 (2026-12-05)

### Fixes

- Directory scans no longer follow symlink loops: each real directory is scanned once, even when a link points back up the tree or a second link leads to the same folder.
- A subdirectory that can't be read no longer aborts the whole scan (at startup or in `append`/`load`): plim prints `plim: skipping '<dir>': <reason>` and queues the rest.
- When stdout is not a terminal (piped or redirected), the live `\r` progress line is no longer written several times a second; the track header lines still are, and the super-minimal view (`-Q`) prints one plain line per track as it starts.

## 0.3.0 (2026-12-04)

### Security

- Tag text and file names are now sanitized before they are printed: terminal escape sequences and control characters are stripped, so a crafted tag can no longer retitle the window, clear the screen, or put escape bytes into `TERM=dumb` output.
- Files whose header claims a sample rate above 768 kHz are rejected when opened, instead of making plim allocate gigabytes of resampler buffers.
- `--ipc <PATH>` and `plim ctl` no longer delete a regular file sitting at the socket path: only stale sockets are removed, and `--ipc` refuses any existing file that is not a socket.
- Every socket directory, including the parent of an `--ipc` path, must now be private: a real directory (not a symlink), owned by you, with mode `0700`. plim refuses a looser directory and prints a `chmod 700` hint instead of changing its permissions.

### Behavior changes

- The default control socket no longer falls back to `/tmp/plim-<uid>` when the runtime directory fails the private-directory check. plim prints one `control socket off` line and keeps playing (`--no-ipc` hides it); with `--ipc`, the error is still fatal.
- SIGINT, SIGTERM, and SIGHUP now restore the terminal, remove the socket, and exit with 128 + the signal number (for example, 143 for SIGTERM). A panic in any thread does the same and exits with 101, instead of leaving a hung player that plays nothing.
- A track that fails to open now prints `plim: skipping '<name>': <reason>`, and one that fails partway through prints `plim: '<name>' stopped early: <reason>`, instead of ending silently.
- `--loop` over a queue where no track plays now stops instead of retrying forever.
- Rust 1.88 is now the declared minimum version; older toolchains get a clear version error.
- Security issues are now reported through GitHub private vulnerability reporting (see `SECURITY.md`).

### Fixes

- `--stdio-ipc` keeps serving after an oversized or non-UTF-8 line (it replies with an error and reads on), and stops the player when stdin closes.
- `Esc` and `?` in the cover window now work as in the terminal: `Esc` closes the help before quitting, and `?` toggles it.
- Fixed `Audio stream error` spam under WSL2, where older ALSA PulseAudio plugins return EIO in a tight retry loop: each distinct stream error is now printed once per stream, up to 8 messages.

## 0.2 (2026-12-03)

- Added local JSON IPC (`plim ctl`) over user-private per-PID Unix sockets (`0700` dir, `0600` socket) and cross-platform `--stdio-ipc` mode for controlling playback, inspecting status/device/SSH context, and mutating queues (`append`, `load`, `jump`) without a background daemon.
- Added live view cycling (`v`) between normal, minimal (`-q`), and single-line (`-Q`) modes, consistent track/view dividers, and standardized `Artist - Title` display with an optional `Album (Date)` line in minimal mode.
- Added `,` and `.` track navigation mirroring `<` and `>`, plus synchronized `▶`/`⏸ Artist - Title [idx/total] (XX%)` titlebar updates.
- Paused the underlying OS audio stream across `Ctrl+Z` suspend/resume and suppressed benign xrun/device-reroute warnings so backgrounding (`bg`) is silent.
- Added zero-escape `TERM=dumb` support using `\r` + space padding, inline plain-text `?` help, and `(not displayed)` cover-art indicators on non-graphics terminals.

## 0.1.1 (2026-12-03)

- Fixed ID3v1 30-byte tag truncation by prioritizing ID3v2 and other rich metadata formats over ID3v1, and added subtle theme-native ANSI styling with `NO_COLOR` fallback.

## 0.1.0 (2026-12-03)

- Initial release of `plim` (Play Local Inline Music): a single-binary, pure-Rust command-line audio player using Symphonia + `symphonia-opus` (MP3, FLAC, Ogg/Vorbis, Opus, AAC/M4A, ALAC, WAV, AIFF, MKV/WebM) with `cpal` audio output and `rubato` FFT resampling.
- Added inline `mpv`-style output (no alternate screen or TUI), keyboard playback controls, dismissable `?` inline help, minimal (`-q`) and single-line (`-Q`) modes, and Unix background job control (`&` and `Ctrl+Z` → `bg`/`fg`).
- Added embedded and directory fallback (`cover.*`/`folder.*`) album art rendered inline via Kitty, iTerm2, and Sixel protocols, or in an optional borderless square window (`--cover=window`).
