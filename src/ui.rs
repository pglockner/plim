use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;

use crate::audio::OutputInfo;
use crate::cli::OutputVerbosity;
use crate::cover::CoverArt;
use crate::decoder::TrackInfo;

pub const VOLUME_STEP: i32 = 5;

const HELP_ROWS: &[(&str, &str, &str, &str)] = &[
    ("Space / p", "Pause / resume", "← / →", "Seek -5s/+5s"),
    ("↓ / ↑", "Seek -60s/+60s", "9 / 0", "Volume - / +"),
    ("- / +", "Volume - / +", "m", "Toggle mute"),
    ("< / > , .", "Prev / Next", "Enter", "Next track"),
    ("v", "Cycle view mode", "Ctrl+Z", "Suspend (bg)"),
    ("?", "Toggle help", "q / Esc", "Quit"),
];
const HELP_LINE_COUNT: usize = 8;

// Standard 16-color / SGR styling helpers (theme-native, graceful fallback when NO_COLOR or non-TTY).
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const ITALIC: &str = "\x1b[3m";
const BOLD_ITALIC: &str = "\x1b[1;3m";
const BOLD_ITALIC_CYAN: &str = "\x1b[1;3;36m";
const CYAN: &str = "\x1b[36m";
const MAGENTA: &str = "\x1b[35m";
const BOLD_MAGENTA: &str = "\x1b[1;35m";
const YELLOW: &str = "\x1b[33m";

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

/// Returns `true` when ANSI color/style sequences should be emitted (respects `NO_COLOR`).
pub fn use_ansi_style() -> bool {
    stdout_supports_ansi() && std::env::var_os("NO_COLOR").is_none()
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

/// Write a complete line cleanly in both raw mode and normal mode (using `\r\n`).
pub fn write_line(text: &str) {
    let mut out = io::stdout().lock();
    let _ = write!(out, "{text}\r\n");
    let _ = out.flush();
}

/// Print a subtle horizontal divider between tracks or view transitions.
pub fn print_divider() {
    if io::stdout().is_terminal() && !is_foreground_tty() {
        return;
    }
    if use_ansi_style() {
        write_line(&format!(
            "{DIM}────────────────────────────────────────{RESET}"
        ));
    } else {
        write_line("----------------------------------------");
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

/// The file stem (or name) shown when a track has no title tag, sanitized for the terminal.
/// The file name (with extension), safe to print.
pub fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    sanitize(&name.to_string_lossy())
}

fn file_label(path: &Path) -> String {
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

    let pct = duration_secs.filter(|&d| d > 0.0).map(|dur| {
        let pos = pos_secs.clamp(0.0, dur);
        ((pos / dur) * 100.0).round().clamp(0.0, 100.0) as u32
    });

    match pct {
        Some(p) => format!("{icon} {label}{queue_tag} ({p}%)"),
        None => format!("{icon} {label}{queue_tag}"),
    }
}

/// Update the terminal window titlebar via OSC 0 (only emits when foreground ANSI TTY).
pub fn set_terminal_title(title: &str) {
    if !stdout_supports_ansi() || !is_foreground_tty() {
        return;
    }
    let clean = sanitize(title);
    let mut out = io::stdout().lock();
    let _ = write!(out, "\x1b]0;{clean}\x07");
    let _ = out.flush();
}

/// Format the one-line app header banner (`plim v0.1.0`), italicized when ANSI styling is active.
pub fn format_app_banner(styled: bool) -> String {
    let ver = env!("CARGO_PKG_VERSION");
    if styled {
        format!("{BOLD_ITALIC_CYAN}plim{RESET} {DIM}v{ver}{RESET}")
    } else {
        format!("plim v{ver}")
    }
}

/// Print the stylized app header line once at startup in normal output mode.
pub fn print_app_banner(verbosity: OutputVerbosity) {
    if verbosity != OutputVerbosity::Normal {
        return;
    }
    if io::stdout().is_terminal() && !is_foreground_tty() {
        return;
    }
    let line = format_app_banner(use_ansi_style());
    write_line(&line);
}

/// Format the stylized header title line (`♪  Artist - Title (1/18)`), using italic styling
/// when ANSI is active and falling back cleanly to plain text otherwise.
pub fn format_track_title_line(
    path: &Path,
    track: &TrackInfo,
    track_idx: usize,
    total_tracks: usize,
    styled: bool,
) -> String {
    let title = match track.tags.title.as_deref() {
        Some(t) if !t.trim().is_empty() => t.to_string(),
        _ => file_label(path),
    };

    let artist = track
        .tags
        .artist
        .as_deref()
        .filter(|s| !s.trim().is_empty());

    let queue_suffix = if total_tracks > 1 {
        format!(" ({}/{})", track_idx + 1, total_tracks)
    } else {
        String::new()
    };

    if styled {
        match artist {
            Some(a) => format!(
                "{CYAN}♪{RESET}  {ITALIC}{a}{RESET} {DIM}-{RESET} {BOLD_ITALIC}{title}{RESET}{DIM}{queue_suffix}{RESET}"
            ),
            None => {
                format!("{CYAN}♪{RESET}  {BOLD_ITALIC}{title}{RESET}{DIM}{queue_suffix}{RESET}")
            }
        }
    } else {
        match artist {
            Some(a) => format!("♪  {a} - {title}{queue_suffix}"),
            None => format!("♪  {title}{queue_suffix}"),
        }
    }
}

/// Format the optional dim `Album (Date)` subline shown in minimal (`-q`) mode.
pub fn format_minimal_album_line(track: &TrackInfo, styled: bool) -> Option<String> {
    let album = track.tags.album.as_deref()?.trim();
    if album.is_empty() {
        return None;
    }
    let date = track
        .tags
        .date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let text = match date {
        Some(d) => format!("   {album} ({d})"),
        None => format!("   {album}"),
    };

    if styled {
        Some(format!("{DIM}{text}{RESET}"))
    } else {
        Some(text)
    }
}

/// Print track header according to the selected output verbosity mode.
#[allow(clippy::too_many_arguments)]
pub fn print_track_header(
    path: &Path,
    track_idx: usize,
    total_tracks: usize,
    track: &TrackInfo,
    cover: Option<&CoverArt>,
    cover_displayed: bool,
    ao: &OutputInfo,
    verbosity: OutputVerbosity,
) {
    if verbosity == OutputVerbosity::SuperMinimal {
        return;
    }

    let styled = use_ansi_style();
    let mut out = io::stdout().lock();

    let title_line = format_track_title_line(path, track, track_idx, total_tracks, styled);
    let _ = write!(out, "{title_line}\r\n");

    if verbosity == OutputVerbosity::Minimal {
        if let Some(album_line) = format_minimal_album_line(track, styled) {
            let _ = write!(out, "{album_line}\r\n");
        }
        let _ = out.flush();
        return;
    }

    if let Some(c) = cover {
        let suffix = if cover_displayed {
            ""
        } else {
            " (not displayed)"
        };
        if styled {
            let _ = write!(
                out,
                "{CYAN}●{RESET} {BOLD}Image{RESET}  {DIM}'{}' ({} {}x{}){suffix}{RESET}\r\n",
                c.label, c.format_name, c.width, c.height
            );
        } else {
            let _ = write!(
                out,
                "● Image  '{}' ({} {}x{}){suffix}\r\n",
                c.label, c.format_name, c.width, c.height
            );
        }
    }

    let audio_detail = match track.bitrate_kbps {
        Some(kbps) => format!(
            "({} {}ch {} Hz {} kbps)",
            track.codec_name, track.channels, track.sample_rate, kbps
        ),
        None => format!(
            "({} {}ch {} Hz)",
            track.codec_name, track.channels, track.sample_rate
        ),
    };
    if styled {
        let _ = write!(
            out,
            "{CYAN}●{RESET} {BOLD}Audio{RESET}  {DIM}{audio_detail}{RESET}\r\n"
        );
    } else {
        let _ = write!(out, "● Audio  {audio_detail}\r\n");
    }

    if !track.tags.is_empty() {
        if styled {
            let _ = write!(out, "{BOLD}File tags:{RESET}\r\n");
        } else {
            let _ = write!(out, "File tags:\r\n");
        }
        for (key, val) in track.tags.entries() {
            if styled {
                let _ = write!(out, "  {CYAN}{key}:{RESET} {val}\r\n");
            } else {
                let _ = write!(out, "  {key}: {val}\r\n");
            }
        }
    }

    if styled {
        let _ = write!(
            out,
            "{MAGENTA}AO:{RESET} {DIM}[{}] {}Hz {} {}ch{RESET}\r\n",
            ao.host_name,
            ao.sample_rate,
            ao.channel_layout_name(),
            ao.channels
        );
    } else {
        let _ = write!(
            out,
            "AO: [{}] {}Hz {} {}ch\r\n",
            ao.host_name,
            ao.sample_rate,
            ao.channel_layout_name(),
            ao.channels
        );
    }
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

/// Format the inline `mpv`-style playback status line (plain text).
#[cfg(test)]
pub fn format_status_line(
    pos_secs: f64,
    duration_secs: Option<f64>,
    paused: bool,
    transient_osd: Option<&str>,
) -> String {
    format_status_line_impl(pos_secs, duration_secs, paused, transient_osd, false)
}

fn format_status_line_impl(
    pos_secs: f64,
    duration_secs: Option<f64>,
    paused: bool,
    transient_osd: Option<&str>,
    styled: bool,
) -> String {
    let pos = match duration_secs {
        Some(dur) => pos_secs.clamp(0.0, dur.max(0.0)),
        None => pos_secs.max(0.0),
    };

    let prefix = if paused {
        if styled {
            format!("{BOLD_MAGENTA}(Paused){RESET} ")
        } else {
            "(Paused) ".to_string()
        }
    } else {
        String::new()
    };

    let mut line = match duration_secs {
        Some(dur) if dur > 0.0 => {
            let pct = ((pos / dur) * 100.0).round().clamp(0.0, 100.0) as u32;
            if styled {
                format!(
                    "{prefix}{BOLD}A:{RESET} {} {DIM}/{RESET} {} {DIM}({pct}%){RESET}",
                    format_time(pos),
                    format_time(dur)
                )
            } else {
                format!(
                    "{prefix}A: {} / {} ({pct}%)",
                    format_time(pos),
                    format_time(dur)
                )
            }
        }
        _ => {
            if styled {
                format!("{prefix}{BOLD}A:{RESET} {}", format_time(pos))
            } else {
                format!("{prefix}A: {}", format_time(pos))
            }
        }
    };

    if let Some(osd) = transient_osd {
        if styled {
            line.push_str(&format!("  {YELLOW}{osd}{RESET}"));
        } else {
            line.push_str("  ");
            line.push_str(osd);
        }
    }

    line
}

/// Format the single-line super-minimal status line (plain text).
#[cfg(test)]
pub fn format_super_minimal_line(
    track_label: &str,
    track_idx: usize,
    total_tracks: usize,
    pos_secs: f64,
    duration_secs: Option<f64>,
    paused: bool,
    transient_osd: Option<&str>,
) -> String {
    format_super_minimal_line_impl(
        track_label,
        track_idx,
        total_tracks,
        pos_secs,
        duration_secs,
        paused,
        transient_osd,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn format_super_minimal_line_impl(
    track_label: &str,
    track_idx: usize,
    total_tracks: usize,
    pos_secs: f64,
    duration_secs: Option<f64>,
    paused: bool,
    transient_osd: Option<&str>,
    styled: bool,
) -> String {
    let pos = match duration_secs {
        Some(dur) => pos_secs.clamp(0.0, dur.max(0.0)),
        None => pos_secs.max(0.0),
    };

    let icon = if styled {
        if paused {
            format!("{BOLD_MAGENTA}⏸{RESET}")
        } else {
            format!("{CYAN}▶{RESET}")
        }
    } else if paused {
        "⏸".to_string()
    } else {
        "▶".to_string()
    };

    let queue_tag = if total_tracks > 1 {
        format!(" [{}/{}]", track_idx + 1, total_tracks)
    } else {
        String::new()
    };

    let mut line = match duration_secs {
        Some(dur) if dur > 0.0 => {
            let pct = ((pos / dur) * 100.0).round().clamp(0.0, 100.0) as u32;
            if styled {
                format!(
                    "{icon} {ITALIC}{track_label}{RESET}{DIM}{queue_tag}{RESET}  {} {DIM}/{RESET} {} {DIM}({pct}%){RESET}",
                    format_time(pos),
                    format_time(dur)
                )
            } else {
                format!(
                    "{icon} {track_label}{queue_tag}  {} / {} ({pct}%)",
                    format_time(pos),
                    format_time(dur)
                )
            }
        }
        _ => {
            if styled {
                format!(
                    "{icon} {ITALIC}{track_label}{RESET}{DIM}{queue_tag}{RESET}  {}",
                    format_time(pos)
                )
            } else {
                format!("{icon} {track_label}{queue_tag}  {}", format_time(pos))
            }
        }
    };

    if let Some(osd) = transient_osd {
        if styled {
            line.push_str(&format!("  {YELLOW}{osd}{RESET}"));
        } else {
            line.push_str("  ");
            line.push_str(osd);
        }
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
    last_len: usize,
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
            last_len: 0,
            has_printed: false,
            help_visible: false,
        }
    }

    pub fn is_help_visible(&self) -> bool {
        self.help_visible
    }

    pub fn set_total_tracks(&mut self, total: usize) {
        self.total_tracks = total;
        self.last_rendered.clear();
    }

    pub fn set_verbosity(&mut self, verbosity: OutputVerbosity) {
        self.verbosity = verbosity;
        self.last_rendered.clear();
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
        let styled = use_ansi_style();

        match self.verbosity {
            OutputVerbosity::SuperMinimal => format_super_minimal_line_impl(
                &self.track_label,
                self.track_idx,
                self.total_tracks,
                pos_secs,
                duration_secs,
                paused,
                osd,
                styled,
            ),
            OutputVerbosity::Normal | OutputVerbosity::Minimal => {
                format_status_line_impl(pos_secs, duration_secs, paused, osd, styled)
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
            if stdout_supports_ansi() {
                let _ = write!(out, "\r{line}\x1b[K");
            } else {
                // Pure CR + space-padding fallback for TERM=dumb / non-ANSI terminals (zero ESC bytes).
                let cur_len = line.chars().count();
                let pad = self.last_len.saturating_sub(cur_len);
                if pad > 0 {
                    let _ = write!(out, "\r{line}{:pad$}", "");
                } else {
                    let _ = write!(out, "\r{line}");
                }
                self.last_len = cur_len;
            }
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
    /// On non-ANSI (`TERM=dumb`) terminals, prints the help block inline between plain ASCII dividers
    /// (with zero ESC bytes) and resumes the live status line right underneath.
    pub fn toggle_help(&mut self) {
        if !is_foreground_tty() {
            return;
        }
        if !stdout_supports_ansi() {
            self.print_plain_help();
            return;
        }
        if self.help_visible {
            self.hide_help();
        } else {
            self.show_help();
        }
    }

    fn print_plain_help(&mut self) {
        self.finish(true);
        let mut out = io::stdout().lock();
        let _ = write!(out, "----------------------------------------\r\n");
        for (k1, d1, k2, d2) in HELP_ROWS {
            let _ = write!(out, "  {k1:<9}   {d1:<16}   {k2:<7}   {d2}\r\n");
        }
        let _ = write!(out, "----------------------------------------\r\n");
        let _ = out.flush();
    }

    fn show_help(&mut self) {
        if self.help_visible {
            return;
        }
        let styled = use_ansi_style();
        let mut out = io::stdout().lock();
        // Ensure status line is printed on the current row first.
        if !self.has_printed {
            let _ = write!(out, "\r{}\x1b[K", self.last_rendered);
            self.has_printed = true;
        }
        // Print help lines directly below the status line (without trailing newline on the last
        // line), then move the cursor back up to the status line row so playback status keeps
        // updating live right above the help box.
        if styled {
            let _ = write!(
                out,
                "\r\n{DIM}─────────────────────────────────────────────────────────{RESET}\x1b[K"
            );
            for (k1, d1, k2, d2) in HELP_ROWS {
                let _ = write!(
                    out,
                    "\r\n  {CYAN}{k1:<9}{RESET}   {d1:<16}   {CYAN}{k2:<7}{RESET}   {d2}\x1b[K"
                );
            }
            let _ = write!(
                out,
                "\r\n{DIM}──────────────── Press ? or Esc to dismiss ──────────────{RESET}\x1b[K"
            );
        } else {
            let _ = write!(
                out,
                "\r\n─────────────────────────────────────────────────────────\x1b[K"
            );
            for (k1, d1, k2, d2) in HELP_ROWS {
                let _ = write!(out, "\r\n  {k1:<9}   {d1:<16}   {k2:<7}   {d2}\x1b[K");
            }
            let _ = write!(
                out,
                "\r\n──────────────── Press ? or Esc to dismiss ──────────────\x1b[K"
            );
        }
        let _ = write!(out, "\x1b[{HELP_LINE_COUNT}A\r{}\x1b[K", self.last_rendered);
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
    fn format_track_title_line_plain_and_styled() {
        let info = TrackInfo {
            codec_name: "mp3".into(),
            sample_rate: 48000,
            channels: 2,
            duration_secs: Some(300.0),
            bitrate_kbps: Some(320),
            tags: TrackTags {
                artist: Some("Machine Girl".into()),
                title: Some("Glass Ocean".into()),
                ..Default::default()
            },
            embedded_cover: None,
        };
        assert_eq!(
            format_track_title_line(Path::new("01.mp3"), &info, 0, 18, false),
            "♪  Machine Girl - Glass Ocean (1/18)"
        );
        let styled = format_track_title_line(Path::new("01.mp3"), &info, 0, 1, true);
        assert!(styled.contains("\x1b[3mMachine Girl\x1b[0m"));
        assert!(styled.contains("\x1b[1;3mGlass Ocean\x1b[0m"));
    }

    #[test]
    fn format_minimal_album_line_variants() {
        let mut info = TrackInfo {
            codec_name: "mp3".into(),
            sample_rate: 48000,
            channels: 2,
            duration_secs: None,
            bitrate_kbps: None,
            tags: TrackTags {
                album: Some("Neon White OST 1 - The Wicked Heart".into()),
                date: Some("2022".into()),
                ..Default::default()
            },
            embedded_cover: None,
        };
        assert_eq!(
            format_minimal_album_line(&info, false).as_deref(),
            Some("   Neon White OST 1 - The Wicked Heart (2022)")
        );
        info.tags.date = None;
        assert_eq!(
            format_minimal_album_line(&info, false).as_deref(),
            Some("   Neon White OST 1 - The Wicked Heart")
        );
        info.tags.album = None;
        assert_eq!(format_minimal_album_line(&info, false), None);
    }

    #[test]
    fn format_app_banner_plain_and_styled() {
        let plain = format_app_banner(false);
        assert_eq!(plain, format!("plim v{}", env!("CARGO_PKG_VERSION")));
        let styled = format_app_banner(true);
        assert!(styled.contains("\x1b[1;3;36mplim\x1b[0m"));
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
}
