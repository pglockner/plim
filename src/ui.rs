use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;

use crate::audio::OutputInfo;
use crate::cli::OutputVerbosity;
use crate::cover::CoverArt;
use crate::decoder::TrackInfo;

pub const VOLUME_STEP: i32 = 5;

const HELP_LINES: &[&str] = &[
    "─────────────────────────────────────────────────────────",
    "  Space / p   Pause / resume     ← / →     Seek -5s/+5s  ",
    "  ↓ / ↑       Seek -60s/+60s     9 / 0     Volume - / +  ",
    "  - / +       Volume - / +       m         Toggle mute   ",
    "  < / >       Prev / Next        Enter     Next track    ",
    "  Ctrl+Z      Suspend (bg)       q / Esc   Quit          ",
    "──────────────── Press ? or Esc to dismiss ──────────────",
];

static RAW_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static TITLE_PUSHED: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    TogglePause,
    Seek(f64),
    VolumeDelta(i32),
    ToggleMute,
    PrevTrack,
    NextTrack,
    ToggleHelp,
    Suspend,
    Escape,
    Quit,
}

/// Returns `true` when stdin is a TTY and this process belongs to the foreground process group.
/// Returns `false` when piped or running in the background (`&` or after `Ctrl+Z` + `bg`).
pub fn is_foreground_tty() -> bool {
    if !io::stdin().is_terminal() {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: tcgetpgrp/getpgrp are pure POSIX queries with no memory safety preconditions.
        unsafe {
            let fg_pgrp = libc::tcgetpgrp(libc::STDIN_FILENO);
            fg_pgrp > 0 && fg_pgrp == libc::getpgrp()
        }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Returns `true` when stdout is an interactive ANSI-capable terminal.
pub fn stdout_supports_ansi() -> bool {
    if !io::stdout().is_terminal() {
        return false;
    }
    std::env::var("TERM")
        .map(|t| !t.eq_ignore_ascii_case("dumb"))
        .unwrap_or(true)
}

/// Suspend the current process via `SIGTSTP` on Unix (standard `Ctrl+Z` job control).
#[cfg(unix)]
pub fn raise_sigtstp() {
    // SAFETY: raising SIGTSTP invokes standard OS job-control stop behavior.
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
}

#[cfg(not(unix))]
pub fn raise_sigtstp() {}

/// Install a panic hook that always restores terminal raw mode and title before printing panic output.
pub fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TITLE_PUSHED.swap(false, Ordering::SeqCst) {
                let _ = io::stdout().write_all(b"\x1b[23;0t");
            }
            if RAW_MODE_ACTIVE.swap(false, Ordering::SeqCst) {
                let _ = terminal::disable_raw_mode();
                let _ = io::stdout().write_all(b"\r\n");
                let _ = io::stdout().flush();
            }
            prev_hook(info);
        }));
    });
}

/// RAII guard for raw-mode stdin and terminal titlebar restoration, aware of Unix job control.
/// Never enters the alternate screen buffer.
pub struct TerminalGuard {
    raw_enabled: bool,
    title_pushed: bool,
}

impl TerminalGuard {
    pub fn enter() -> Self {
        install_panic_hook();
        let mut guard = Self {
            raw_enabled: false,
            title_pushed: false,
        };
        guard.sync_foreground();
        guard
    }

    pub fn is_foreground_active(&self) -> bool {
        self.raw_enabled
    }

    /// Synchronize raw mode and titlebar stack with whether we are currently in the foreground.
    /// Returns `true` if the terminal is foreground-interactive after synchronization.
    pub fn sync_foreground(&mut self) -> bool {
        let fg = is_foreground_tty();
        if fg && !self.raw_enabled {
            if terminal::enable_raw_mode().is_ok() {
                RAW_MODE_ACTIVE.store(true, Ordering::SeqCst);
                self.raw_enabled = true;
            }
            if stdout_supports_ansi() && !self.title_pushed {
                let mut out = io::stdout().lock();
                let _ = out.write_all(b"\x1b[22;0t");
                let _ = out.flush();
                TITLE_PUSHED.store(true, Ordering::SeqCst);
                self.title_pushed = true;
            }
        } else if !fg && self.raw_enabled {
            self.suspend();
        }
        self.raw_enabled
    }

    /// Restore terminal state cleanly before suspending (`Ctrl+Z`) or moving to background.
    pub fn suspend(&mut self) {
        if self.title_pushed {
            if TITLE_PUSHED.swap(false, Ordering::SeqCst) && is_foreground_tty() {
                let mut out = io::stdout().lock();
                let _ = out.write_all(b"\x1b[23;0t");
                let _ = out.flush();
            }
            self.title_pushed = false;
        }
        if self.raw_enabled {
            if RAW_MODE_ACTIVE.swap(false, Ordering::SeqCst) {
                let _ = terminal::disable_raw_mode();
            }
            self.raw_enabled = false;
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.suspend();
    }
}

/// Write a complete line cleanly in both raw mode and normal mode (using `\r\n`).
pub fn write_line(text: &str) {
    let mut out = io::stdout().lock();
    let _ = write!(out, "{text}\r\n");
    let _ = out.flush();
}

/// Write a clean warning line to stderr without breaking raw-mode alignment.
pub fn write_warning(text: &str) {
    let mut err = io::stderr().lock();
    let _ = write!(err, "{text}\r\n");
    let _ = err.flush();
}

/// Compute a short human-readable track label (used in minimal/super-minimal output).
pub fn track_short_label(path: &Path, track: &TrackInfo) -> String {
    let fallback = path
        .file_stem()
        .or_else(|| path.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("track");

    match (&track.tags.artist, &track.tags.title) {
        (Some(artist), Some(title)) => format!("{artist} - {title}"),
        (None, Some(title)) => title.clone(),
        _ => fallback.to_string(),
    }
}

/// Format the window/terminal titlebar strictly as `title / artist / percent`.
pub fn format_titlebar(
    path: &Path,
    track: &TrackInfo,
    pos_secs: f64,
    duration_secs: Option<f64>,
) -> String {
    let title = track
        .tags
        .title
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            path.file_stem()
                .or_else(|| path.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("track")
        });

    let artist = track
        .tags
        .artist
        .as_deref()
        .filter(|s| !s.trim().is_empty());

    let pct = duration_secs.filter(|&d| d > 0.0).map(|dur| {
        let pos = pos_secs.clamp(0.0, dur);
        ((pos / dur) * 100.0).round().clamp(0.0, 100.0) as u32
    });

    match (artist, pct) {
        (Some(a), Some(p)) => format!("{title} / {a} / {p}%"),
        (Some(a), None) => format!("{title} / {a}"),
        (None, Some(p)) => format!("{title} / {p}%"),
        (None, None) => title.to_string(),
    }
}

/// Update the terminal window titlebar via OSC 0 (only emits when foreground ANSI TTY).
pub fn set_terminal_title(title: &str) {
    if !stdout_supports_ansi() || !is_foreground_tty() {
        return;
    }
    let clean: String = title
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let mut out = io::stdout().lock();
    let _ = write!(out, "\x1b]0;{clean}\x07");
    let _ = out.flush();
}

/// Print track header according to the selected output verbosity mode.
pub fn print_track_header(
    path: &Path,
    track_idx: usize,
    total_tracks: usize,
    track: &TrackInfo,
    cover: Option<&CoverArt>,
    ao: &OutputInfo,
    verbosity: OutputVerbosity,
) {
    if verbosity == OutputVerbosity::SuperMinimal {
        return;
    }

    let mut out = io::stdout().lock();

    if verbosity == OutputVerbosity::Minimal {
        let label = track_short_label(path, track);
        if total_tracks > 1 {
            let _ = write!(out, "Playing: {label} ({}/{})\r\n", track_idx + 1, total_tracks);
        } else {
            let _ = write!(out, "Playing: {label}\r\n");
        }
        let _ = out.flush();
        return;
    }

    let display_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_else(|| path.to_str().unwrap_or("track"));

    if total_tracks > 1 {
        let _ = write!(
            out,
            "Playing: {} ({}/{})\r\n",
            display_name,
            track_idx + 1,
            total_tracks
        );
    }

    if let Some(c) = cover {
        let _ = write!(
            out,
            "● Image  '{}' ({} {}x{})\r\n",
            c.label, c.format_name, c.width, c.height
        );
    }

    match track.bitrate_kbps {
        Some(kbps) => {
            let _ = write!(
                out,
                "● Audio  ({} {}ch {} Hz {} kbps)\r\n",
                track.codec_name, track.channels, track.sample_rate, kbps
            );
        }
        None => {
            let _ = write!(
                out,
                "● Audio  ({} {}ch {} Hz)\r\n",
                track.codec_name, track.channels, track.sample_rate
            );
        }
    }

    if !track.tags.is_empty() {
        let _ = write!(out, "File tags:\r\n");
        for (key, val) in track.tags.entries() {
            let _ = write!(out, "  {key}: {val}\r\n");
        }
    }

    let _ = write!(
        out,
        "AO: [{}] {}Hz {} {}ch\r\n",
        ao.host_name,
        ao.sample_rate,
        ao.channel_layout_name(),
        ao.channels
    );
    let _ = out.flush();
}

/// Format seconds as `HH:MM:SS`.
pub fn format_time(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let hours = clamped / 3600;
    let mins = (clamped % 3600) / 60;
    let seconds = clamped % 60;
    format!("{hours:02}:{mins:02}:{seconds:02}")
}

/// Format the inline `mpv`-style playback status line.
pub fn format_status_line(
    pos_secs: f64,
    duration_secs: Option<f64>,
    paused: bool,
    transient_osd: Option<&str>,
) -> String {
    let pos = match duration_secs {
        Some(dur) => pos_secs.clamp(0.0, dur.max(0.0)),
        None => pos_secs.max(0.0),
    };

    let prefix = if paused { "(Paused) " } else { "" };

    let mut line = match duration_secs {
        Some(dur) if dur > 0.0 => {
            let pct = ((pos / dur) * 100.0).round().clamp(0.0, 100.0) as u32;
            format!(
                "{prefix}A: {} / {} ({pct}%)",
                format_time(pos),
                format_time(dur)
            )
        }
        _ => format!("{prefix}A: {}", format_time(pos)),
    };

    if let Some(osd) = transient_osd {
        line.push_str("  ");
        line.push_str(osd);
    }

    line
}

/// Format the single-line super-minimal status line.
pub fn format_super_minimal_line(
    track_label: &str,
    track_idx: usize,
    total_tracks: usize,
    pos_secs: f64,
    duration_secs: Option<f64>,
    paused: bool,
    transient_osd: Option<&str>,
) -> String {
    let pos = match duration_secs {
        Some(dur) => pos_secs.clamp(0.0, dur.max(0.0)),
        None => pos_secs.max(0.0),
    };

    let icon = if paused { "⏸" } else { "▶" };
    let queue_tag = if total_tracks > 1 {
        format!(" [{}/{}]", track_idx + 1, total_tracks)
    } else {
        String::new()
    };

    let mut line = match duration_secs {
        Some(dur) if dur > 0.0 => {
            let pct = ((pos / dur) * 100.0).round().clamp(0.0, 100.0) as u32;
            format!(
                "{icon} {track_label}{queue_tag}  {} / {} ({pct}%)",
                format_time(pos),
                format_time(dur)
            )
        }
        _ => format!("{icon} {track_label}{queue_tag}  {}", format_time(pos)),
    };

    if let Some(osd) = transient_osd {
        line.push_str("  ");
        line.push_str(osd);
    }

    line
}

/// Manages the in-place `\r` status line, transient OSD messages, and dismissable `?` inline help.
pub struct StatusLine {
    verbosity: OutputVerbosity,
    track_label: String,
    track_idx: usize,
    total_tracks: usize,
    transient: Option<(String, Instant)>,
    last_rendered: String,
    has_printed: bool,
    help_visible: bool,
}

impl StatusLine {
    pub fn new(
        verbosity: OutputVerbosity,
        track_label: String,
        track_idx: usize,
        total_tracks: usize,
    ) -> Self {
        Self {
            verbosity,
            track_label,
            track_idx,
            total_tracks,
            transient: None,
            last_rendered: String::new(),
            has_printed: false,
            help_visible: false,
        }
    }

    pub fn is_help_visible(&self) -> bool {
        self.help_visible
    }

    pub fn show_transient(&mut self, msg: impl Into<String>, duration: Duration) {
        self.transient = Some((msg.into(), Instant::now() + duration));
    }

    pub fn render_string(
        &mut self,
        pos_secs: f64,
        duration_secs: Option<f64>,
        paused: bool,
    ) -> String {
        let now = Instant::now();
        if let Some((_, expires)) = &self.transient
            && now >= *expires
        {
            self.transient = None;
        }
        let osd = self.transient.as_ref().map(|(s, _)| s.as_str());

        match self.verbosity {
            OutputVerbosity::SuperMinimal => format_super_minimal_line(
                &self.track_label,
                self.track_idx,
                self.total_tracks,
                pos_secs,
                duration_secs,
                paused,
                osd,
            ),
            OutputVerbosity::Normal | OutputVerbosity::Minimal => {
                format_status_line(pos_secs, duration_secs, paused, osd)
            }
        }
    }

    pub fn update(&mut self, pos_secs: f64, duration_secs: Option<f64>, paused: bool) {
        // Avoid writing to stdout while backgrounded so we never clobber the user's shell prompt
        // or trigger SIGTTOU when `stty tostop` is active.
        if io::stdout().is_terminal() && !is_foreground_tty() {
            return;
        }

        let line = self.render_string(pos_secs, duration_secs, paused);
        if line != self.last_rendered {
            let mut out = io::stdout().lock();
            let _ = write!(out, "\r{line}\x1b[K");
            let _ = out.flush();
            self.last_rendered = line;
            self.has_printed = true;
        }
    }

    /// Force redraw of the status line (e.g. after returning from `Ctrl+Z` / `fg`).
    pub fn invalidate(&mut self) {
        self.last_rendered.clear();
    }

    /// Toggle inline keyboard-controls overlay below the status line without entering alternate screen.
    pub fn toggle_help(&mut self) {
        if !stdout_supports_ansi() || !is_foreground_tty() {
            return;
        }
        if self.help_visible {
            self.hide_help();
        } else {
            self.show_help();
        }
    }

    fn show_help(&mut self) {
        if self.help_visible {
            return;
        }
        let mut out = io::stdout().lock();
        // Ensure status line is printed on the current row first.
        if !self.has_printed {
            let _ = write!(out, "\r{}\x1b[K", self.last_rendered);
            self.has_printed = true;
        }
        // Print help lines directly below the status line (without trailing newline on the last
        // line), then move the cursor back up to the status line row so playback status keeps
        // updating live right above the help box.
        for line in HELP_LINES {
            let _ = write!(out, "\r\n{line}\x1b[K");
        }
        let _ = write!(out, "\x1b[{}A\r{}\x1b[K", HELP_LINES.len(), self.last_rendered);
        let _ = out.flush();
        self.help_visible = true;
    }

    /// Erase the inline help overlay cleanly and return cursor to the status line row.
    pub fn hide_help(&mut self) {
        if !self.help_visible {
            return;
        }
        let mut out = io::stdout().lock();
        // Move down one row (first line of help), clear from cursor to end of screen, move back
        // up to the status line row, and redraw the status line.
        let _ = write!(out, "\r\n\x1b[J\x1b[1A\r{}\x1b[K", self.last_rendered);
        let _ = out.flush();
        self.help_visible = false;
    }

    /// Commit the current status line with a newline when finishing a track or exiting.
    pub fn finish(&mut self, newline: bool) {
        self.hide_help();
        if newline && self.has_printed && (!io::stdout().is_terminal() || is_foreground_tty()) {
            let mut out = io::stdout().lock();
            let _ = write!(out, "\r\n");
            let _ = out.flush();
            self.has_printed = false;
            self.last_rendered.clear();
        }
    }
}

/// Poll terminal stdin for a key event and map it to a playback `Command`.
pub fn poll_terminal_command(timeout: Duration) -> Option<Command> {
    if !is_foreground_tty() {
        return None;
    }
    if !event::poll(timeout).ok()? {
        return None;
    }
    match event::read().ok()? {
        Event::Key(key) if key.kind != KeyEventKind::Release => map_crossterm_key(key),
        _ => None,
    }
}

pub fn map_crossterm_key(key: KeyEvent) -> Option<Command> {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char('c') | KeyCode::Char('C') => Some(Command::Quit),
            KeyCode::Char('z') | KeyCode::Char('Z') => Some(Command::Suspend),
            _ => None,
        };
    }

    match key.code {
        KeyCode::Char(' ') | KeyCode::Char('p') | KeyCode::Char('P') => Some(Command::TogglePause),
        KeyCode::Left => Some(Command::Seek(-5.0)),
        KeyCode::Right => Some(Command::Seek(5.0)),
        KeyCode::Down => Some(Command::Seek(-60.0)),
        KeyCode::Up => Some(Command::Seek(60.0)),
        KeyCode::Char('9') | KeyCode::Char('-') | KeyCode::Char('_') => {
            Some(Command::VolumeDelta(-VOLUME_STEP))
        }
        KeyCode::Char('0') | KeyCode::Char('+') | KeyCode::Char('=') => {
            Some(Command::VolumeDelta(VOLUME_STEP))
        }
        KeyCode::Char('m') | KeyCode::Char('M') => Some(Command::ToggleMute),
        KeyCode::Char('<') => Some(Command::PrevTrack),
        KeyCode::Char('>') | KeyCode::Enter => Some(Command::NextTrack),
        KeyCode::Char('?') => Some(Command::ToggleHelp),
        KeyCode::Esc => Some(Command::Escape),
        KeyCode::Char('q') | KeyCode::Char('Q') => Some(Command::Quit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::TrackTags;

    #[test]
    fn format_time_cases() {
        assert_eq!(format_time(0.0), "00:00:00");
        assert_eq!(format_time(-3.0), "00:00:00");
        assert_eq!(format_time(11.9), "00:00:11");
        assert_eq!(format_time(300.0), "00:05:00");
        assert_eq!(format_time(3661.0), "01:01:01");
    }

    #[test]
    fn format_status_line_variants() {
        assert_eq!(
            format_status_line(11.0, Some(300.0), false, None),
            "A: 00:00:11 / 00:05:00 (4%)"
        );
        assert_eq!(
            format_status_line(11.0, Some(300.0), true, None),
            "(Paused) A: 00:00:11 / 00:05:00 (4%)"
        );
        assert_eq!(
            format_status_line(11.0, Some(300.0), false, Some("Volume: 85%")),
            "A: 00:00:11 / 00:05:00 (4%)  Volume: 85%"
        );
        assert_eq!(format_status_line(11.0, None, false, None), "A: 00:00:11");
    }

    #[test]
    fn format_super_minimal_line_variants() {
        assert_eq!(
            format_super_minimal_line("Artist - Song", 0, 1, 11.0, Some(300.0), false, None),
            "▶ Artist - Song  00:00:11 / 00:05:00 (4%)"
        );
        assert_eq!(
            format_super_minimal_line(
                "Artist - Song",
                1,
                10,
                11.0,
                Some(300.0),
                true,
                Some("Volume: 80%")
            ),
            "⏸ Artist - Song [2/10]  00:00:11 / 00:05:00 (4%)  Volume: 80%"
        );
    }

    #[test]
    fn format_titlebar_shows_title_artist_percent() {
        let info = TrackInfo {
            codec_name: "flac".into(),
            sample_rate: 44100,
            channels: 2,
            duration_secs: Some(200.0),
            bitrate_kbps: None,
            tags: TrackTags {
                artist: Some("Miles Davis".into()),
                title: Some("So What".into()),
                ..Default::default()
            },
            embedded_cover: None,
        };
        assert_eq!(
            format_titlebar(Path::new("/music/01.flac"), &info, 50.0, Some(200.0)),
            "So What / Miles Davis / 25%"
        );

        // Fallback when tags are absent
        let untagged = TrackInfo {
            tags: TrackTags::default(),
            ..info
        };
        assert_eq!(
            format_titlebar(Path::new("/music/demo_track.flac"), &untagged, 100.0, Some(200.0)),
            "demo_track / 50%"
        );
    }

    #[test]
    fn keybindings_map_correctly() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(map_crossterm_key(key(KeyCode::Char(' '))), Some(Command::TogglePause));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('p'))), Some(Command::TogglePause));
        assert_eq!(map_crossterm_key(key(KeyCode::Left)), Some(Command::Seek(-5.0)));
        assert_eq!(map_crossterm_key(key(KeyCode::Right)), Some(Command::Seek(5.0)));
        assert_eq!(map_crossterm_key(key(KeyCode::Down)), Some(Command::Seek(-60.0)));
        assert_eq!(map_crossterm_key(key(KeyCode::Up)), Some(Command::Seek(60.0)));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('9'))), Some(Command::VolumeDelta(-5)));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('0'))), Some(Command::VolumeDelta(5)));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('-'))), Some(Command::VolumeDelta(-5)));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('+'))), Some(Command::VolumeDelta(5)));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('m'))), Some(Command::ToggleMute));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('<'))), Some(Command::PrevTrack));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('>'))), Some(Command::NextTrack));
        assert_eq!(map_crossterm_key(key(KeyCode::Enter)), Some(Command::NextTrack));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('?'))), Some(Command::ToggleHelp));
        assert_eq!(map_crossterm_key(key(KeyCode::Char('q'))), Some(Command::Quit));
        assert_eq!(map_crossterm_key(key(KeyCode::Esc)), Some(Command::Escape));
        assert_eq!(
            map_crossterm_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Command::Quit)
        );
        assert_eq!(
            map_crossterm_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)),
            Some(Command::Suspend)
        );
    }
}
