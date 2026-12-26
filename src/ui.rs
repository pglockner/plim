use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;

use crate::cli::OutputVerbosity;
use crate::decoder::TrackInfo;
use crate::view::{self, Status, Term, TrackHeader};

pub const VOLUME_STEP: i32 = 5;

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
    CycleView,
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

/// Why the player must stop on its own: 0 while running, `SHUTDOWN_PANIC` after a thread
/// panicked, otherwise the number of the terminating signal that arrived.
static SHUTDOWN: AtomicI32 = AtomicI32::new(0);
const SHUTDOWN_PANIC: i32 = -1;

/// A request to stop playback that did not come from the user's keys or IPC.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shutdown {
    Signal(i32),
    Panic,
}

impl Shutdown {
    /// Shell convention: 128 + signal number; 101 (Rust's panic code) after a panic.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Signal(sig) => u8::try_from(128 + sig).unwrap_or(1),
            Self::Panic => 101,
        }
    }
}

/// Returns the pending shutdown, if a signal or a panic asked the player to stop.
pub fn pending_shutdown() -> Option<Shutdown> {
    match SHUTDOWN.load(Ordering::SeqCst) {
        0 => None,
        SHUTDOWN_PANIC => Some(Shutdown::Panic),
        sig => Some(Shutdown::Signal(sig)),
    }
}

/// Turn SIGINT, SIGTERM and SIGHUP into a clean shutdown: the player loop sees the request,
/// leaves raw mode and removes its socket. A second signal falls back to the default action.
#[cfg(unix)]
pub fn install_signal_handlers() {
    extern "C" fn on_signal(sig: libc::c_int) {
        // Only async-signal-safe work here: an atomic store, or `signal` + `raise`.
        if SHUTDOWN
            .compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // SAFETY: both calls are async-signal-safe and only reset/re-raise this signal.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
                libc::raise(sig);
            }
        }
    }

    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only touches an atomic and async-signal-safe libc calls.
        unsafe {
            libc::signal(sig, handler);
        }
    }
}

#[cfg(not(unix))]
pub fn install_signal_handlers() {}

/// Install a panic hook that always restores terminal raw mode, title, and IPC socket cleanup,
/// and asks the player loop to stop (a panic on any thread leaves the player unusable).
pub fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ =
                SHUTDOWN.compare_exchange(0, SHUTDOWN_PANIC, Ordering::SeqCst, Ordering::SeqCst);
            crate::ipc::cleanup_registered_socket();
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

/// Write a clean warning line to stderr without breaking raw-mode alignment.
/// The text is sanitized, since warnings often quote file names.
pub fn write_warning(text: &str) {
    let mut err = io::stderr().lock();
    let _ = write!(err, "{}\r\n", sanitize(text));
    let _ = err.flush();
}

/// Make untrusted text (tags, file names) safe to print: drop terminal escape sequences and
/// every other control character, and turn tabs and line breaks into spaces.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => skip_csi(&mut chars),
                Some(']' | 'P' | 'X' | '^' | '_') => skip_control_string(&mut chars),
                _ => {} // two-character sequence such as `ESC c`
            },
            '\u{9b}' => skip_csi(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_control_string(&mut chars),
            '\t' | '\n' | '\r' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Skip CSI parameter and intermediate bytes up to and including the final byte.
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for c in chars.by_ref() {
        if !('\x20'..='\x3f').contains(&c) {
            break;
        }
    }
}

/// Skip an OSC/DCS-style string up to its terminator (BEL, `ESC \`, or C1 ST).
fn skip_control_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\x07' | '\u{9c}' => break,
            '\x1b' => {
                chars.next_if_eq(&'\\');
                break;
            }
            _ => {}
        }
    }
}

/// The file name (with extension), safe to print.
pub fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    sanitize(&name.to_string_lossy())
}

/// The file stem (or name) shown when a track has no title tag, sanitized for the terminal.
pub fn file_label(path: &Path) -> String {
    let name = path
        .file_stem()
        .or_else(|| path.file_name())
        .map(|n| n.to_string_lossy())
        .unwrap_or_else(|| "track".into());
    sanitize(&name)
}

/// Compute a short human-readable track label (used in minimal/super-minimal output).
pub fn track_short_label(path: &Path, track: &TrackInfo) -> String {
    match (&track.tags.artist, &track.tags.title) {
        (Some(artist), Some(title)) => format!("{artist} - {title}"),
        (None, Some(title)) => title.clone(),
        _ => file_label(path),
    }
}

/// Format the window/terminal titlebar to match super-minimal without the ticking timer:
/// `▶ Artist - Title [1/18] (42%)` (or `⏸ ...` when paused).
pub fn format_titlebar(
    path: &Path,
    track: &TrackInfo,
    track_idx: usize,
    total_tracks: usize,
    pos_secs: f64,
    duration_secs: Option<f64>,
    paused: bool,
) -> String {
    let icon = if paused { "⏸" } else { "▶" };
    let label = track_short_label(path, track);
    let queue_tag = if total_tracks > 1 {
        format!(" [{}/{}]", track_idx + 1, total_tracks)
    } else {
        String::new()
    };

    match progress(pos_secs, duration_secs).1 {
        Some(p) => format!("{icon} {label}{queue_tag} ({p}%)"),
        None => format!("{icon} {label}{queue_tag}"),
    }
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

/// Playback position clamped to the track, and the whole percentage played when the duration
/// is known.
pub fn progress(pos_secs: f64, duration_secs: Option<f64>) -> (f64, Option<u32>) {
    match duration_secs {
        Some(dur) if dur > 0.0 => {
            let pos = pos_secs.clamp(0.0, dur);
            (pos, Some(((pos / dur) * 100.0).round() as u32))
        }
        Some(_) => (0.0, None),
        None => (pos_secs.max(0.0), None),
    }
}

/// How long a short status message such as `Volume: 80%` stays on the status line.
const OSD_DURATION: Duration = Duration::from_millis(1500);

/// Everything plim draws in the terminal while it plays: the startup banner, track headers and
/// dividers, the live `\r` status line with its short messages, the `?` help, and the window
/// title. The current view's renderer (`view::View`) decides what the text is; `Screen` decides
/// whether it may be written now: never in `--stdio-ipc` mode (stdout carries JSON), never to a
/// terminal while plim is a background job, and without cursor control on a dumb terminal.
pub struct Screen<W: Write = io::Stdout> {
    out: W,
    term: Term,
    mode: OutputVerbosity,
    /// `--stdio-ipc`: stdout belongs to JSON replies, so nothing is drawn.
    quiet: bool,
    stdout_tty: bool,
    /// Whether plim is the foreground job of its terminal; asked again before every write.
    foreground: fn() -> bool,
    // The current track's status line.
    label: String,
    index: usize,
    total: usize,
    transient: Option<(String, Instant)>,
    last_rendered: String,
    last_len: usize,
    has_printed: bool,
    help_visible: bool,
}

impl Screen {
    pub fn new(mode: OutputVerbosity, quiet: bool) -> Self {
        Self::with_output(
            io::stdout(),
            Term::detect(),
            mode,
            quiet,
            io::stdout().is_terminal(),
            is_foreground_tty,
        )
    }
}

impl<W: Write> Screen<W> {
    fn with_output(
        out: W,
        term: Term,
        mode: OutputVerbosity,
        quiet: bool,
        stdout_tty: bool,
        foreground: fn() -> bool,
    ) -> Self {
        Self {
            out,
            term,
            mode,
            quiet,
            stdout_tty,
            foreground,
            label: String::new(),
            index: 0,
            total: 0,
            transient: None,
            last_rendered: String::new(),
            last_len: 0,
            has_printed: false,
            help_visible: false,
        }
    }

    pub fn mode(&self) -> OutputVerbosity {
        self.mode
    }

    /// Output may be written: not in quiet mode, and to a terminal only from the foreground, so
    /// we never clobber the user's shell prompt or trigger SIGTTOU when `stty tostop` is set.
    fn can_write(&self) -> bool {
        !self.quiet && (!self.stdout_tty || (self.foreground)())
    }

    /// Keys, the help box and the window title apply: plim is the terminal's foreground job.
    fn interactive(&self) -> bool {
        !self.quiet && (self.foreground)()
    }

    fn emit(&mut self, text: &str) {
        let _ = self.out.write_all(text.as_bytes());
        let _ = self.out.flush();
    }

    /// Print a warning line to stderr, unless in quiet mode.
    pub fn warn(&self, text: &str) {
        if !self.quiet {
            write_warning(text);
        }
    }

    /// The `plim vX.Y.Z` line, printed once at startup in views that show it.
    pub fn banner(&mut self) {
        if self.can_write() && self.mode.view().banner() {
            let line = view::banner(self.term) + "\r\n";
            self.emit(&line);
        }
    }

    /// The divider before the next track's output, in views that separate tracks.
    pub fn track_divider(&mut self) {
        if self.mode.view().divides_tracks() {
            self.divider();
        }
    }

    fn divider(&mut self) {
        if self.can_write() {
            let line = view::divider(self.term) + "\r\n";
            self.emit(&line);
        }
    }

    /// The current view's header for a track.
    pub fn header(&mut self, track: &TrackHeader<'_>) {
        if self.can_write() {
            let mut text = self.mode.view().header(track, self.term);
            if text.is_empty() && !self.stdout_tty {
                // A view that is only the live line gets no redraws off a terminal, so name the
                // track once as it starts: the window title's text, no styling.
                let title = format_titlebar(
                    track.path,
                    track.info,
                    track.index,
                    track.total,
                    0.0,
                    None,
                    false,
                );
                text = sanitize(&title) + "\r\n";
            }
            if !text.is_empty() {
                self.emit(&text);
            }
        }
    }

    /// Switch to the next view: end the status line and draw a divider; the caller then draws
    /// the new view's header. `None` in quiet mode, where the view never changes.
    pub fn cycle_view(&mut self) -> Option<OutputVerbosity> {
        if self.quiet {
            return None;
        }
        self.finish();
        self.divider();
        self.mode = self.mode.next();
        self.last_rendered.clear();
        self.show_transient(format!("View: {}", self.mode.label()));
        Some(self.mode)
    }

    /// Start a new track's status line.
    pub fn start_track(&mut self, label: String, index: usize, total: usize) {
        self.label = label;
        self.index = index;
        self.total = total;
        self.transient = None;
        self.last_rendered.clear();
        self.last_len = 0;
        self.has_printed = false;
        self.help_visible = false;
    }

    pub fn is_help_visible(&self) -> bool {
        self.help_visible
    }

    pub fn set_total_tracks(&mut self, total: usize) {
        self.total = total;
        self.last_rendered.clear();
    }

    /// Show a short message (such as `Volume: 80%`) on the status line for a moment.
    pub fn show_transient(&mut self, msg: impl Into<String>) {
        self.transient = Some((msg.into(), Instant::now() + OSD_DURATION));
    }

    /// Redraw the status line in place when it changed.
    pub fn update(&mut self, pos_secs: f64, duration_secs: Option<f64>, paused: bool) {
        // The live line is for a terminal: piped or redirected output gets no `\r` redraws.
        if !self.can_write() || !self.stdout_tty {
            return;
        }
        if let Some((_, expires)) = &self.transient
            && Instant::now() >= *expires
        {
            self.transient = None;
        }
        let status = Status {
            label: &self.label,
            index: self.index,
            total: self.total,
            pos_secs,
            duration_secs,
            paused,
            osd: self.transient.as_ref().map(|(s, _)| s.as_str()),
        };
        let line = self.mode.view().status(&status, self.term);
        if line == self.last_rendered {
            return;
        }
        let frame = if self.term.ansi() {
            format!("\r{line}\x1b[K")
        } else {
            // No escape bytes: pad with spaces over whatever the previous line left behind.
            let len = line.chars().count();
            let pad = self.last_len.saturating_sub(len);
            self.last_len = len;
            format!("\r{line}{:pad$}", "")
        };
        self.emit(&frame);
        self.last_rendered = line;
        self.has_printed = true;
    }

    /// Force a redraw of the status line (e.g. after returning from `Ctrl+Z` / `fg`).
    pub fn invalidate(&mut self) {
        self.last_rendered.clear();
    }

    /// Set the terminal window title (OSC 0) from the foreground of an ANSI terminal.
    pub fn set_title(&mut self, title: &str) {
        if self.interactive() && self.term.ansi() {
            let text = format!("\x1b]0;{}\x07", sanitize(title));
            self.emit(&text);
        }
    }

    /// Toggle the key help below the status line, without an alternate screen. A dumb terminal
    /// gets the help as plain lines, and the status line resumes underneath.
    pub fn toggle_help(&mut self) {
        if !self.interactive() {
            return;
        }
        if !self.term.ansi() {
            self.finish();
            let text: String = view::help(self.term)
                .into_iter()
                .map(|line| line + "\r\n")
                .collect();
            self.emit(&text);
        } else if self.help_visible {
            self.hide_help();
        } else {
            self.show_help();
        }
    }

    /// Draw the help box below the status line, then move back up so the status line keeps
    /// updating above it.
    fn show_help(&mut self) {
        if self.help_visible {
            return;
        }
        let mut text = String::new();
        if !self.has_printed {
            text.push_str(&format!("\r{}\x1b[K", self.last_rendered));
            self.has_printed = true;
        }
        let lines = view::help(self.term);
        for line in &lines {
            text.push_str(&format!("\r\n\x1b[K{line}"));
        }
        text.push_str(&format!(
            "\x1b[{}A\r{}\x1b[K",
            lines.len(),
            self.last_rendered
        ));
        self.emit(&text);
        self.help_visible = true;
    }

    /// Erase the help box and return to the status line.
    pub fn hide_help(&mut self) {
        if !self.help_visible {
            return;
        }
        // Down one row (the first help line), clear to the end of the screen, back up to the
        // status line, and redraw it.
        let text = format!("\r\n\x1b[J\x1b[1A\r{}\x1b[K", self.last_rendered);
        self.emit(&text);
        self.help_visible = false;
    }

    /// End the status line with a newline, when finishing a track, changing view or exiting.
    pub fn finish(&mut self) {
        self.hide_help();
        if self.has_printed && self.can_write() {
            self.emit("\r\n");
            self.has_printed = false;
            self.last_rendered.clear();
            self.last_len = 0;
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
    // No binding uses Alt. Ignoring it also keeps stray ESC-prefixed input from acting as keys:
    // crossterm reads `ESC _` (the start of a late Kitty graphics reply) as Alt+`_`.
    if key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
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
        KeyCode::Char('<') | KeyCode::Char(',') => Some(Command::PrevTrack),
        KeyCode::Char('>') | KeyCode::Char('.') | KeyCode::Enter => Some(Command::NextTrack),
        KeyCode::Char('v') | KeyCode::Char('V') => Some(Command::CycleView),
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

    /// A track whose tags, file name and cover label carry escape sequences (raw, as if a
    /// decoder path forgot to sanitize), or a clean one.
    fn sample_track(crafted: bool) -> (std::path::PathBuf, TrackInfo, crate::cover::CoverArt) {
        let (path, tags, cover_label) = if crafted {
            (
                "/music/\x1b[2Jnamed.flac",
                TrackTags {
                    artist: Some("\x1b[31mBand\u{9b}31m".into()),
                    title: Some("Evil\x1b]0;pwned\x07 Song".into()),
                    album: Some("Album\x1bP+q\x1b\\".into()),
                    date: Some("2024\r\n".into()),
                    ..Default::default()
                },
                "cover\x1b]0;pwned\x07.png",
            )
        } else {
            (
                "/music/01.flac",
                TrackTags {
                    artist: Some("Band".into()),
                    title: Some("Song".into()),
                    album: Some("Album".into()),
                    date: Some("2024".into()),
                    ..Default::default()
                },
                "cover.png",
            )
        };
        let info = TrackInfo {
            codec_name: "flac".into(),
            sample_rate: 44100,
            channels: 2,
            duration_secs: Some(200.0),
            bitrate_kbps: Some(900),
            tags,
            embedded_cover: None,
        };
        let cover = crate::cover::CoverArt {
            label: cover_label.into(),
            format_name: "png".into(),
            width: 1,
            height: 1,
            image: image::DynamicImage::new_rgb8(1, 1),
        };
        (path.into(), info, cover)
    }

    /// Everything a foreground session on a terminal writes in one view.
    fn session_bytes(term: Term, mode: OutputVerbosity, crafted: bool) -> String {
        play_session(
            Screen::with_output(Vec::new(), term, mode, false, true, || true),
            crafted,
        )
    }

    /// Everything a session writes when stdout is piped or redirected.
    fn piped_bytes(mode: OutputVerbosity, crafted: bool) -> String {
        play_session(
            Screen::with_output(Vec::new(), Term::Dumb, mode, false, false, || true),
            crafted,
        )
    }

    /// Drive a screen through banner, header, status redraws with short messages and a pause,
    /// title, help on and off, a view change and the end of the track; return what it wrote.
    fn play_session(mut screen: Screen<Vec<u8>>, crafted: bool) -> String {
        let (path, info, cover) = sample_track(crafted);
        let ao = crate::audio::OutputInfo {
            host_name: "coreaudio".into(),
            device_name: "Speakers".into(),
            sample_rate: 44100,
            channels: 2,
        };
        let header = TrackHeader {
            path: &path,
            info: &info,
            index: 0,
            total: 2,
            cover: Some(&cover),
            cover_displayed: false,
            ao: &ao,
        };
        screen.banner();
        screen.header(&header);
        screen.start_track(track_short_label(&path, &info), 0, 2);
        screen.update(1.0, Some(200.0), false);
        screen.show_transient("Volume: 80%");
        screen.update(2.0, Some(200.0), true);
        screen.set_title(&format_titlebar(&path, &info, 0, 2, 2.0, Some(200.0), true));
        screen.toggle_help();
        screen.update(3.0, None, false);
        screen.toggle_help();
        screen.cycle_view();
        screen.header(&header);
        screen.update(4.0, Some(200.0), false);
        screen.track_divider();
        screen.finish();
        String::from_utf8(screen.out).unwrap()
    }

    const VIEWS: [OutputVerbosity; 3] = [
        OutputVerbosity::Normal,
        OutputVerbosity::Minimal,
        OutputVerbosity::SuperMinimal,
    ];

    #[test]
    fn dumb_terminal_gets_no_escape_bytes() {
        for mode in VIEWS {
            for crafted in [false, true] {
                let out = session_bytes(Term::Dumb, mode, crafted);
                assert!(
                    !out.contains('\x1b'),
                    "{mode:?}, crafted={crafted}: {out:?}"
                );
                // The help and the status line were really written.
                assert!(out.contains("Pause / resume") && out.contains("00:00:04"));
            }
        }
    }

    /// After a line as wide as the terminal the cursor is still on the last column, so an erase
    /// there takes the line's last character: each help line is cleared first.
    #[test]
    fn help_lines_are_cleared_before_they_are_written() {
        let mode = OutputVerbosity::Normal;
        let mut screen = Screen::with_output(Vec::new(), Term::Color, mode, false, true, || true);
        screen.toggle_help();
        let out = String::from_utf8(screen.out).unwrap();
        for line in view::help(Term::Color) {
            assert!(out.contains(&format!("\x1b[K{line}")), "{line:?}");
            assert!(!out.contains(&format!("{line}\x1b[K")), "{line:?}");
        }
    }

    #[test]
    fn quiet_or_background_screen_writes_nothing() {
        for mode in VIEWS {
            // --stdio-ipc: stdout carries JSON replies only.
            let quiet = Screen::with_output(Vec::new(), Term::Color, mode, true, true, || true);
            assert_eq!(play_session(quiet, false), "", "{mode:?} quiet");
            // A background job must not write to its terminal.
            let background =
                Screen::with_output(Vec::new(), Term::Color, mode, false, true, || false);
            assert_eq!(play_session(background, false), "", "{mode:?} background");
        }
    }

    #[test]
    fn piped_output_has_no_live_line() {
        for mode in VIEWS {
            let out = piped_bytes(mode, false);
            assert!(!out.contains("00:00:0"), "{mode:?}: {out:?}");
        }
        // The single-line view still names the track, once, as it starts.
        let out = piped_bytes(OutputVerbosity::SuperMinimal, false);
        assert!(out.starts_with("▶ Band - Song [1/2]\r\n"), "{out:?}");
    }

    #[test]
    fn file_text_cannot_inject_terminal_sequences() {
        for term in [Term::Color, Term::Mono, Term::Dumb] {
            for mode in VIEWS {
                let out = session_bytes(term, mode, true) + &piped_bytes(mode, true);
                for injected in ["pwned", "\x1b[2J", "\x1b[31m", "\u{9b}", "\x1bP", "2024\r"] {
                    assert!(
                        !out.contains(injected),
                        "{term:?} {mode:?} let {injected:?} through: {out:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn format_titlebar_matches_super_minimal_without_timer() {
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
            format_titlebar(
                Path::new("/music/01.flac"),
                &info,
                0,
                5,
                50.0,
                Some(200.0),
                false
            ),
            "▶ Miles Davis - So What [1/5] (25%)"
        );
        assert_eq!(
            format_titlebar(
                Path::new("/music/01.flac"),
                &info,
                0,
                1,
                50.0,
                Some(200.0),
                true
            ),
            "⏸ Miles Davis - So What (25%)"
        );

        // Fallback when tags are absent
        let untagged = TrackInfo {
            tags: TrackTags::default(),
            ..info
        };
        assert_eq!(
            format_titlebar(
                Path::new("/music/demo_track.flac"),
                &untagged,
                0,
                1,
                100.0,
                Some(200.0),
                false
            ),
            "▶ demo_track (50%)"
        );
    }

    #[test]
    fn keybindings_map_correctly() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char(' '))),
            Some(Command::TogglePause)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('p'))),
            Some(Command::TogglePause)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Left)),
            Some(Command::Seek(-5.0))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Right)),
            Some(Command::Seek(5.0))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Down)),
            Some(Command::Seek(-60.0))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Up)),
            Some(Command::Seek(60.0))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('9'))),
            Some(Command::VolumeDelta(-5))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('0'))),
            Some(Command::VolumeDelta(5))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('-'))),
            Some(Command::VolumeDelta(-5))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('+'))),
            Some(Command::VolumeDelta(5))
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('m'))),
            Some(Command::ToggleMute)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('<'))),
            Some(Command::PrevTrack)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char(','))),
            Some(Command::PrevTrack)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('>'))),
            Some(Command::NextTrack)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('.'))),
            Some(Command::NextTrack)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Enter)),
            Some(Command::NextTrack)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('v'))),
            Some(Command::CycleView)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('?'))),
            Some(Command::ToggleHelp)
        );
        assert_eq!(
            map_crossterm_key(key(KeyCode::Char('q'))),
            Some(Command::Quit)
        );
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

    #[test]
    fn alt_modified_keys_are_ignored() {
        // A Kitty graphics reply arriving after the probe gave up starts with `ESC _`, which
        // crossterm reads as Alt+`_`; unmodified `_` is Volume−.
        let alt_underscore = KeyEvent::new(KeyCode::Char('_'), KeyModifiers::ALT);
        assert_eq!(map_crossterm_key(alt_underscore), None);
    }
}
