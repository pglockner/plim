//! What plim prints for a track: one renderer per view mode.
//!
//! Renderers only build strings; `ui::Screen` decides when to write them. All text goes through
//! `Line`, so two rules hold for every renderer: file text (tags, names) is sanitized, and
//! escape bytes appear only on an ANSI terminal (`Term::Dumb` output has none).

use std::path::Path;

use crate::audio::OutputInfo;
use crate::cli::OutputVerbosity;
use crate::cover::CoverArt;
use crate::decoder::TrackInfo;
use crate::ui::{file_label, format_time, progress, sanitize};

// Standard 16-color SGR styles (theme-native).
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

/// Left column: moving through the music. Right column: sound, view and leaving.
const HELP_ROWS: &[(&str, &str, &str, &str)] = &[
    ("Space / p", "Pause / resume", "9/0, -/+", "Volume - / +"),
    ("← / →", "Seek -5s/+5s", "m", "Toggle mute"),
    ("↓ / ↑", "Seek -60s/+60s", "v", "Cycle view"),
    ("< / ,", "Previous track", "Ctrl+Z", "Suspend (bg)"),
    ("> / . / Enter", "Next track", "q / Esc", "Quit"),
];

/// What the terminal on stdout accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Term {
    /// An ANSI terminal with colors and styles.
    Color,
    /// An ANSI terminal with `NO_COLOR` set: cursor control, but no colors or styles.
    Mono,
    /// `TERM=dumb`, or stdout is not a terminal: plain text without a single escape byte.
    Dumb,
}

impl Term {
    pub fn detect() -> Self {
        if !crate::ui::stdout_supports_ansi() {
            Self::Dumb
        } else if std::env::var_os("NO_COLOR").is_some() {
            Self::Mono
        } else {
            Self::Color
        }
    }

    /// Whether cursor control (clear to end of line, cursor up, window title) may be written.
    pub fn ansi(self) -> bool {
        self != Self::Dumb
    }
}

/// Output under construction. Every piece of text is sanitized on the way in, and `paint`
/// styles it only on a color terminal: the one place both output rules are enforced.
struct Line {
    term: Term,
    buf: String,
}

impl Line {
    fn new(term: Term) -> Self {
        Self {
            term,
            buf: String::new(),
        }
    }

    fn text(mut self, text: &str) -> Self {
        self.buf.push_str(&sanitize(text));
        self
    }

    fn paint(mut self, style: &str, text: &str) -> Self {
        if self.term == Term::Color {
            self.buf.push_str(style);
            self.buf.push_str(&sanitize(text));
            self.buf.push_str(RESET);
        } else {
            self.buf.push_str(&sanitize(text));
        }
        self
    }

    fn end(self) -> String {
        self.buf
    }
}

/// A track as the header shows it.
pub struct TrackHeader<'a> {
    pub path: &'a Path,
    pub info: &'a TrackInfo,
    pub index: usize,
    pub total: usize,
    pub cover: Option<&'a CoverArt>,
    pub cover_displayed: bool,
    pub ao: &'a OutputInfo,
}

/// Playback as the live status line shows it.
pub struct Status<'a> {
    pub label: &'a str,
    pub index: usize,
    pub total: usize,
    pub pos_secs: f64,
    pub duration_secs: Option<f64>,
    pub paused: bool,
    /// A short-lived message such as `Volume: 80%`.
    pub osd: Option<&'a str>,
}

/// One view mode: what it prints when a track starts, its live status line, and its policy for
/// cover art, the startup banner and dividers between tracks.
pub trait View {
    /// The lines printed when a track starts or the view is entered, each ending in `\r\n`.
    fn header(&self, track: &TrackHeader<'_>, term: Term) -> String;

    /// The live status line, without a line ending.
    fn status(&self, status: &Status<'_>, term: Term) -> String;

    /// Whether this view draws cover art inline in the terminal.
    fn inline_cover(&self) -> bool {
        false
    }

    /// Whether the `plim vX.Y.Z` banner is printed when plim starts in this view.
    fn banner(&self) -> bool {
        false
    }

    /// Whether a divider separates one track's output from the next.
    fn divides_tracks(&self) -> bool {
        true
    }
}

/// Full mpv-style output: title, cover and audio details, file tags, audio output.
struct NormalView;
/// A title line and an optional `Album (Date)` line.
struct MinimalView;
/// No header; everything is on the status line.
struct SingleLineView;

impl OutputVerbosity {
    pub fn view(self) -> &'static dyn View {
        match self {
            Self::Normal => &NormalView,
            Self::Minimal => &MinimalView,
            Self::SuperMinimal => &SingleLineView,
        }
    }
}

impl View for NormalView {
    fn header(&self, track: &TrackHeader<'_>, term: Term) -> String {
        let mut lines = vec![title_line(
            track.path,
            track.info,
            track.index,
            track.total,
            term,
        )];
        let info = track.info;

        if let Some(c) = track.cover {
            let suffix = if track.cover_displayed {
                ""
            } else {
                " (not displayed)"
            };
            let detail = format!(
                "'{}' ({} {}x{}){suffix}",
                c.label, c.format_name, c.width, c.height
            );
            lines.push(detail_line("Image", &detail, term));
        }
        lines.push(audio_line(info, term));
        lines.extend(tag_lines(info, term));

        let ao = track.ao;
        let ao_detail = format!(
            "[{}] {}Hz {} {}ch",
            ao.host_name,
            ao.sample_rate,
            ao.channel_layout_name(),
            ao.channels
        );
        lines.push(
            Line::new(term)
                .paint(MAGENTA, "AO:")
                .text(" ")
                .paint(DIM, &ao_detail)
                .end(),
        );

        end_lines(lines)
    }

    fn status(&self, status: &Status<'_>, term: Term) -> String {
        playback_line(status, term)
    }

    fn inline_cover(&self) -> bool {
        true
    }

    fn banner(&self) -> bool {
        true
    }
}

impl View for MinimalView {
    fn header(&self, track: &TrackHeader<'_>, term: Term) -> String {
        let mut lines = vec![title_line(
            track.path,
            track.info,
            track.index,
            track.total,
            term,
        )];
        lines.extend(album_line(track.info, term));
        end_lines(lines)
    }

    fn status(&self, status: &Status<'_>, term: Term) -> String {
        playback_line(status, term)
    }
}

impl View for SingleLineView {
    fn header(&self, _track: &TrackHeader<'_>, _term: Term) -> String {
        String::new()
    }

    fn status(&self, s: &Status<'_>, term: Term) -> String {
        let (pos, pct) = progress(s.pos_secs, s.duration_secs);
        let (icon_style, icon) = if s.paused {
            (BOLD_MAGENTA, "⏸")
        } else {
            (CYAN, "▶")
        };
        let queue_tag = if s.total > 1 {
            format!(" [{}/{}]", s.index + 1, s.total)
        } else {
            String::new()
        };

        let line = Line::new(term)
            .paint(icon_style, icon)
            .text(" ")
            .paint(ITALIC, s.label)
            .paint(DIM, &queue_tag)
            .text("  ");
        let line = with_times(line, pos, s.duration_secs, pct);
        with_osd(line, s.osd).end()
    }

    fn divides_tracks(&self) -> bool {
        false
    }
}

fn end_lines(lines: Vec<String>) -> String {
    lines.into_iter().map(|line| line + "\r\n").collect()
}

/// What `plim --info` prints for a file: the normal view's header without the audio output
/// line, plus the duration when the container states it. Lines end in `\n` (no raw mode), and
/// the cover is only described, from its header: `'Cover (front)' (png 8x8)`.
pub fn info(path: &Path, info: &TrackInfo, term: Term) -> String {
    let mut lines = vec![title_line(path, info, 0, 1, term)];
    if let Some(c) = &info.embedded_cover {
        let detail = match crate::cover::embedded_dimensions(c) {
            Some((w, h)) => format!("'{}' ({} {w}x{h})", c.label, c.format_hint),
            None => format!("'{}' ({})", c.label, c.format_hint),
        };
        lines.push(detail_line("Image", &detail, term));
    }
    lines.push(audio_line(info, term));
    if let Some(secs) = info.duration_secs {
        lines.push(detail_line("Duration", &format_time(secs), term));
    }
    lines.extend(tag_lines(info, term));
    lines.into_iter().map(|line| line + "\n").collect()
}

/// `● Audio  (mp3 2ch 48000 Hz 320 kbps)`.
fn audio_line(info: &TrackInfo, term: Term) -> String {
    let detail = match info.bitrate_kbps {
        Some(kbps) => format!(
            "({} {}ch {} Hz {} kbps)",
            info.codec_name, info.channels, info.sample_rate, kbps
        ),
        None => format!(
            "({} {}ch {} Hz)",
            info.codec_name, info.channels, info.sample_rate
        ),
    };
    detail_line("Audio", &detail, term)
}

/// `● Name  detail`, as in the `Image` and `Audio` lines.
fn detail_line(name: &str, detail: &str, term: Term) -> String {
    Line::new(term)
        .paint(CYAN, "●")
        .text(" ")
        .paint(BOLD, name)
        .text("  ")
        .paint(DIM, detail)
        .end()
}

/// `File tags:` and one indented `Key: value` line per tag, or nothing for an untagged file.
fn tag_lines(info: &TrackInfo, term: Term) -> Vec<String> {
    if info.tags.is_empty() {
        return Vec::new();
    }
    let tags = info.tags.entries().into_iter().map(|(key, val)| {
        Line::new(term)
            .text("  ")
            .paint(CYAN, &format!("{key}:"))
            .text(" ")
            .text(val)
            .end()
    });
    std::iter::once(Line::new(term).paint(BOLD, "File tags:").end())
        .chain(tags)
        .collect()
}

/// The header title line: `♪  Artist - Title (1/18)`.
pub fn title_line(path: &Path, info: &TrackInfo, index: usize, total: usize, term: Term) -> String {
    let title = match info.tags.title.as_deref() {
        Some(t) if !t.trim().is_empty() => t.to_string(),
        _ => file_label(path),
    };
    let artist = info.tags.artist.as_deref().filter(|s| !s.trim().is_empty());
    let queue_suffix = if total > 1 {
        format!(" ({}/{})", index + 1, total)
    } else {
        String::new()
    };

    let line = Line::new(term).paint(CYAN, "♪").text("  ");
    let line = match artist {
        Some(a) => line.paint(ITALIC, a).text(" ").paint(DIM, "-").text(" "),
        None => line,
    };
    line.paint(BOLD_ITALIC, &title)
        .paint(DIM, &queue_suffix)
        .end()
}

/// The minimal view's dim `Album (Date)` line, when the track has an album tag.
fn album_line(info: &TrackInfo, term: Term) -> Option<String> {
    let album = info.tags.album.as_deref()?.trim();
    if album.is_empty() {
        return None;
    }
    let date = info
        .tags
        .date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let text = match date {
        Some(d) => format!("   {album} ({d})"),
        None => format!("   {album}"),
    };
    Some(Line::new(term).paint(DIM, &text).end())
}

/// The mpv-style status line: `(Paused) A: 00:00:11 / 00:05:00 (4%)  Volume: 85%`.
fn playback_line(s: &Status<'_>, term: Term) -> String {
    let (pos, pct) = progress(s.pos_secs, s.duration_secs);
    let mut line = Line::new(term);
    if s.paused {
        line = line.paint(BOLD_MAGENTA, "(Paused)").text(" ");
    }
    let line = with_times(line.paint(BOLD, "A:").text(" "), pos, s.duration_secs, pct);
    with_osd(line, s.osd).end()
}

/// `00:00:11 / 00:05:00 (4%)`, or just the position when the length is unknown.
fn with_times(line: Line, pos: f64, duration_secs: Option<f64>, pct: Option<u32>) -> Line {
    match (duration_secs, pct) {
        (Some(dur), Some(pct)) => line
            .text(&format_time(pos))
            .text(" ")
            .paint(DIM, "/")
            .text(" ")
            .text(&format_time(dur))
            .text(" ")
            .paint(DIM, &format!("({pct}%)")),
        _ => line.text(&format_time(pos)),
    }
}

fn with_osd(line: Line, osd: Option<&str>) -> Line {
    match osd {
        Some(osd) => line.text("  ").paint(YELLOW, osd),
        None => line,
    }
}

/// The startup banner: `plim v0.3.0`.
pub fn banner(term: Term) -> String {
    Line::new(term)
        .paint(BOLD_ITALIC_CYAN, "plim")
        .text(" ")
        .paint(DIM, &format!("v{}", env!("CARGO_PKG_VERSION")))
        .end()
}

/// The divider printed between tracks and when the view changes.
pub fn divider(term: Term) -> String {
    if term == Term::Color {
        Line::new(term).paint(DIM, &"─".repeat(40)).end()
    } else {
        "-".repeat(40)
    }
}

/// The key help, one string per line. On an ANSI terminal it is a box drawn below the status
/// line; on a dumb terminal, a plain block between dashed rules.
pub fn help(term: Term) -> Vec<String> {
    let rows = HELP_ROWS.iter().map(|(k1, d1, k2, d2)| {
        Line::new(term)
            .text("  ")
            .paint(CYAN, &format!("{k1:<13}"))
            .text(&format!("  {d1:<14}   "))
            .paint(CYAN, &format!("{k2:<8}"))
            .text(&format!("   {d2}"))
            .end()
    });
    let (top, bottom) = if term.ansi() {
        (
            Line::new(term).paint(DIM, &"─".repeat(57)).end(),
            Line::new(term)
                .paint(
                    DIM,
                    "──────────────── Press ? or Esc to dismiss ──────────────",
                )
                .end(),
        )
    } else {
        ("-".repeat(40), "-".repeat(40))
    };
    std::iter::once(top)
        .chain(rows)
        .chain(std::iter::once(bottom))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::TrackTags;

    fn track(tags: TrackTags) -> TrackInfo {
        TrackInfo {
            codec_name: "mp3".into(),
            sample_rate: 48000,
            channels: 2,
            duration_secs: Some(300.0),
            bitrate_kbps: Some(320),
            tags,
            embedded_cover: None,
        }
    }

    fn status<'a>(label: &'a str, total: usize, paused: bool, osd: Option<&'a str>) -> Status<'a> {
        Status {
            label,
            index: 1,
            total,
            pos_secs: 11.0,
            duration_secs: Some(300.0),
            paused,
            osd,
        }
    }

    #[test]
    fn status_lines_per_view() {
        let normal = OutputVerbosity::Normal.view();
        assert_eq!(
            normal.status(&status("x", 1, false, None), Term::Dumb),
            "A: 00:00:11 / 00:05:00 (4%)"
        );
        assert_eq!(
            normal.status(&status("x", 1, true, Some("Volume: 85%")), Term::Dumb),
            "(Paused) A: 00:00:11 / 00:05:00 (4%)  Volume: 85%"
        );
        let unknown_length = Status {
            duration_secs: None,
            ..status("x", 1, false, None)
        };
        assert_eq!(normal.status(&unknown_length, Term::Dumb), "A: 00:00:11");

        let single = OutputVerbosity::SuperMinimal.view();
        assert_eq!(
            single.status(&status("Artist - Song", 1, false, None), Term::Dumb),
            "▶ Artist - Song  00:00:11 / 00:05:00 (4%)"
        );
        assert_eq!(
            single.status(
                &status("Artist - Song", 10, true, Some("Volume: 80%")),
                Term::Dumb
            ),
            "⏸ Artist - Song [2/10]  00:00:11 / 00:05:00 (4%)  Volume: 80%"
        );
    }

    #[test]
    fn title_line_plain_and_styled() {
        let info = track(TrackTags {
            artist: Some("Machine Girl".into()),
            title: Some("Glass Ocean".into()),
            ..Default::default()
        });
        assert_eq!(
            title_line(Path::new("01.mp3"), &info, 0, 18, Term::Dumb),
            "♪  Machine Girl - Glass Ocean (1/18)"
        );
        let styled = title_line(Path::new("01.mp3"), &info, 0, 1, Term::Color);
        assert!(styled.contains("\x1b[3mMachine Girl\x1b[0m"));
        assert!(styled.contains("\x1b[1;3mGlass Ocean\x1b[0m"));
    }

    #[test]
    fn minimal_album_line_variants() {
        let mut info = track(TrackTags {
            album: Some("Neon White OST 1 - The Wicked Heart".into()),
            date: Some("2022".into()),
            ..Default::default()
        });
        assert_eq!(
            album_line(&info, Term::Dumb).as_deref(),
            Some("   Neon White OST 1 - The Wicked Heart (2022)")
        );
        info.tags.date = None;
        assert_eq!(
            album_line(&info, Term::Dumb).as_deref(),
            Some("   Neon White OST 1 - The Wicked Heart")
        );
        info.tags.album = None;
        assert_eq!(album_line(&info, Term::Dumb), None);
    }

    /// `hide_help` and the redraw count one screen row per line, so no line may wrap in a
    /// terminal as wide as the box.
    #[test]
    fn help_lines_fit_the_box() {
        for line in help(Term::Mono) {
            assert!(line.chars().count() <= 57, "{line:?}");
        }
    }

    #[test]
    fn banner_plain_and_styled() {
        assert_eq!(
            banner(Term::Dumb),
            format!("plim v{}", env!("CARGO_PKG_VERSION"))
        );
        assert!(banner(Term::Color).contains("\x1b[1;3;36mplim\x1b[0m"));
    }
}
