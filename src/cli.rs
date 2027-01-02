use std::cmp::Ordering;
use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand, ValueEnum};

/// Supported audio file extensions when scanning directories or globs.
const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "mp4", "aac", "alac", "wav", "wave", "aiff", "aif",
    "aifc", "mkv", "mka", "webm", "caf", "mp2", "mp1",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CoverMode {
    /// Render inline cover art in graphics-capable terminals (Kitty, iTerm2, Sixel).
    Terminal,
    /// Open a lightweight borderless square window displaying cover art.
    Window,
    /// Disable cover art display.
    None,
}

impl CoverMode {
    /// Whether cover art is shown in the given view: the window in every view, inline art only
    /// in views that draw it (the normal view; minimal and single-line suppress it).
    pub fn shows_cover(self, verbosity: OutputVerbosity) -> bool {
        match self {
            Self::None => false,
            Self::Window => true,
            Self::Terminal => verbosity.view().inline_cover(),
        }
    }
}

/// How inline cover art picks its image protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum GraphicsMode {
    /// Known terminals, recognized from environment variables.
    Auto,
    /// Like auto, then ask an unrecognized terminal (macOS and Linux; short delay; may print
    /// stray text).
    Probe,
    /// Kitty graphics protocol.
    Kitty,
    /// iTerm2 inline images.
    Iterm2,
    /// Sixel.
    Sixel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputVerbosity {
    /// Full mpv-style track info, tags, AO line, and status line.
    Normal,
    /// Minimal output: concise track line + live status line (no tags/AO/terminal cover).
    Minimal,
    /// Super-minimal output: single in-place status line across the entire session.
    SuperMinimal,
}

impl OutputVerbosity {
    pub fn next(self) -> Self {
        match self {
            Self::Normal => Self::Minimal,
            Self::Minimal => Self::SuperMinimal,
            Self::SuperMinimal => Self::Normal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Minimal => "minimal",
            Self::SuperMinimal => "single-line",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SeekSpec {
    Delta(f64),
    Absolute(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeSpec {
    Delta(i32),
    Set(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MuteArg {
    On,
    Off,
    Toggle,
}

#[derive(Debug, Clone, Subcommand)]
pub enum TopCommand {
    /// Control a running plim instance via local IPC
    Ctl(CtlArgs),
}

#[derive(Debug, Clone, Parser)]
pub struct CtlArgs {
    /// Target a specific running plim PID (defaults to most recent instance)
    #[arg(long, global = true)]
    pub pid: Option<u32>,

    /// Target an explicit Unix socket path
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub action: CtlAction,
}

#[derive(Debug, Clone, Subcommand)]
pub enum CtlAction {
    /// List active local plim instances
    List,
    /// Print current playback status as JSON
    Status,
    /// Pause playback
    Pause,
    /// Resume playback
    Resume,
    /// Toggle pause/resume
    Toggle,
    /// Stop playback and exit the target instance
    Stop,
    /// Seek relative (+15, -15, +1:00) or absolute (90, 1:30)
    Seek {
        #[arg(allow_hyphen_values = true, value_parser = parse_seek_spec)]
        target: SeekSpec,
    },
    /// Set (0-150) or adjust (+10, -10) playback volume
    Volume {
        #[arg(allow_hyphen_values = true, value_parser = parse_volume_spec)]
        value: VolumeSpec,
    },
    /// Mute, unmute, or toggle mute
    Mute {
        #[arg(value_enum, default_value_t = MuteArg::Toggle)]
        mode: MuteArg,
    },
    /// Skip to the next track
    Next,
    /// Go to the previous track
    Prev,
    /// Jump to a 0-based track index in the queue
    Jump { index: usize },
    /// Print the active playback queue as JSON
    Queue,
    /// Append local audio files, globs, or directories to the active queue
    Append {
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<String>,
    },
    /// Replace the active queue with new local audio files/dirs and start playing immediately
    Load {
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<String>,
    },
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "plim",
    version,
    about = "Play Local Inline Music — a minimal, single-purpose command-line audio player"
)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<TopCommand>,

    /// Audio files, globs, or directories to play
    #[arg(value_name = "INPUT")]
    pub inputs: Vec<String>,

    /// Cover art display mode
    #[arg(long, value_enum, default_value_t = CoverMode::Terminal)]
    pub cover: CoverMode,

    /// Disable cover art display (shorthand for --cover=none)
    #[arg(long)]
    pub no_cover: bool,

    /// Image protocol for inline cover art
    #[arg(long, value_enum, value_name = "MODE", default_value_t = GraphicsMode::Auto)]
    pub graphics: GraphicsMode,

    /// Shuffle the playback queue
    #[arg(long)]
    pub shuffle: bool,

    /// Loop playback when reaching the end of the queue
    #[arg(long = "loop")]
    pub loop_playback: bool,

    /// Initial playback volume (0-150)
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(0..=150))]
    pub volume: u16,

    /// Start playback at a given timestamp (seconds, MM:SS, or HH:MM:SS)
    #[arg(long, value_name = "TIME", value_parser = parse_start_time)]
    pub start: Option<f64>,

    /// Minimal output: hide tags, codec/AO details, and inline cover art
    #[arg(long, short = 'q', visible_alias = "quiet")]
    pub minimal: bool,

    /// Super-minimal single-line output updated in place
    #[arg(long, short = 'Q', visible_alias = "single-line")]
    pub super_minimal: bool,

    /// Bind an explicit local IPC Unix socket path (defaults to per-PID user-private socket)
    #[arg(long, value_name = "PATH", conflicts_with = "no_ipc")]
    pub ipc: Option<PathBuf>,

    /// Disable the local IPC control socket
    #[arg(long)]
    pub no_ipc: bool,

    /// Accept newline-delimited JSON control commands on stdin and emit JSON responses on stdout
    #[arg(long)]
    pub stdio_ipc: bool,

    /// Print each file's title, tags, format and duration, then exit without playing
    #[arg(long, conflicts_with_all = [
        "shuffle", "loop_playback", "volume", "start", "cover", "no_cover", "graphics",
        "ipc", "no_ipc", "stdio_ipc",
    ])]
    pub info: bool,
}

impl Args {
    pub fn output_verbosity(&self) -> OutputVerbosity {
        if self.super_minimal {
            OutputVerbosity::SuperMinimal
        } else if self.minimal {
            OutputVerbosity::Minimal
        } else {
            OutputVerbosity::Normal
        }
    }

    /// The cover mode for this run: `--no-cover` wins, and `--stdio-ipc` turns off inline art
    /// (stdout carries JSON) while keeping `--cover=window`.
    pub fn cover_mode(&self) -> CoverMode {
        match self.cover {
            _ if self.no_cover => CoverMode::None,
            CoverMode::Terminal if self.stdio_ipc => CoverMode::None,
            mode => mode,
        }
    }

    /// The image protocol choice, or `None` when this run draws no inline art (so `--graphics`
    /// is a no-op with `--cover=window`, `--no-cover`, or `--stdio-ipc`).
    pub fn graphics_mode(&self) -> Option<GraphicsMode> {
        (self.cover_mode() == CoverMode::Terminal).then_some(self.graphics)
    }
}

/// Parse a timestamp like `90`, `90.5`, `1:30`, `01:30.5`, or `1:02:03` into seconds.
pub fn parse_start_time(raw: &str) -> Result<f64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("start time cannot be empty".to_string());
    }

    let parts: Vec<&str> = s.split(':').collect();
    let secs = match parts.as_slice() {
        [sec_str] => {
            let secs: f64 = sec_str
                .parse()
                .map_err(|_| format!("invalid start time '{raw}': expected seconds or MM:SS"))?;
            secs
        }
        [min_str, sec_str] => {
            let mins: u64 = min_str
                .parse()
                .map_err(|_| format!("invalid minutes in start time '{raw}'"))?;
            let secs: f64 = sec_str
                .parse()
                .map_err(|_| format!("invalid seconds in start time '{raw}'"))?;
            if secs < 0.0 || secs >= 60.0 || !secs.is_finite() {
                return Err(format!("seconds must be in [0, 60) in '{raw}'"));
            }
            (mins as f64) * 60.0 + secs
        }
        [hr_str, min_str, sec_str] => {
            let hrs: u64 = hr_str
                .parse()
                .map_err(|_| format!("invalid hours in start time '{raw}'"))?;
            let mins: u64 = min_str
                .parse()
                .map_err(|_| format!("invalid minutes in start time '{raw}'"))?;
            let secs: f64 = sec_str
                .parse()
                .map_err(|_| format!("invalid seconds in start time '{raw}'"))?;
            if mins >= 60 {
                return Err(format!("minutes must be in [0, 60) in '{raw}'"));
            }
            if secs < 0.0 || secs >= 60.0 || !secs.is_finite() {
                return Err(format!("seconds must be in [0, 60) in '{raw}'"));
            }
            (hrs as f64) * 3600.0 + (mins as f64) * 60.0 + secs
        }
        _ => {
            return Err(format!(
                "invalid start time '{raw}': expected seconds, MM:SS, or HH:MM:SS"
            ));
        }
    };

    if !secs.is_finite() || secs < 0.0 {
        return Err(format!("start time must be non-negative: '{raw}'"));
    }

    Ok(secs)
}

/// Parse a relative (`+15`, `-15`, `+1:00`, `-0:30`) or absolute (`90`, `1:30`) seek argument.
pub fn parse_seek_spec(raw: &str) -> Result<SeekSpec, String> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('+') {
        let secs = parse_start_time(rest)?;
        Ok(SeekSpec::Delta(secs))
    } else if let Some(rest) = s.strip_prefix('-') {
        let secs = parse_start_time(rest)?;
        Ok(SeekSpec::Delta(-secs))
    } else {
        let secs = parse_start_time(s)?;
        Ok(SeekSpec::Absolute(secs))
    }
}

/// Parse an absolute (`0..=150`) or relative (`+10`, `-10`) volume argument.
pub fn parse_volume_spec(raw: &str) -> Result<VolumeSpec, String> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('+') {
        let delta: i32 = rest
            .parse()
            .map_err(|_| format!("invalid relative volume '{raw}'"))?;
        if !(0..=150).contains(&delta) {
            return Err(format!("volume delta out of range in '{raw}'"));
        }
        Ok(VolumeSpec::Delta(delta))
    } else if let Some(rest) = s.strip_prefix('-') {
        let mag: i32 = rest
            .parse()
            .map_err(|_| format!("invalid relative volume '{raw}'"))?;
        if !(0..=150).contains(&mag) {
            return Err(format!("volume delta out of range in '{raw}'"));
        }
        Ok(VolumeSpec::Delta(-mag))
    } else {
        let val: u16 = s
            .parse()
            .map_err(|_| format!("invalid volume '{raw}': expected 0-150 or ±delta"))?;
        if val > 150 {
            return Err(format!("volume '{val}' exceeds maximum 150"));
        }
        Ok(VolumeSpec::Set(val))
    }
}

/// Returns true if a path has a recognized audio file extension.
pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            let lower = ext.to_ascii_lowercase();
            AUDIO_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// Natural sort comparator: compares digit runs numerically and text ASCII-case-insensitively.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut ia = 0;
    let mut ib = 0;

    while ia < ab.len() && ib < bb.len() {
        let ca = ab[ia];
        let cb = bb[ib];

        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let start_a = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let start_b = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }

            let num_a = &a[start_a..ia];
            let num_b = &b[start_b..ib];

            let trim_a = num_a.trim_start_matches('0');
            let trim_b = num_b.trim_start_matches('0');

            match trim_a
                .len()
                .cmp(&trim_b.len())
                .then_with(|| trim_a.cmp(trim_b))
            {
                Ordering::Equal => {
                    // Preserve deterministic ordering for differing leading zeros (e.g. "01" vs "1").
                    if let ord @ (Ordering::Less | Ordering::Greater) =
                        num_a.len().cmp(&num_b.len())
                    {
                        return ord;
                    }
                }
                ord => return ord,
            }
        } else {
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            if la != lb {
                return la.cmp(&lb);
            }
            ia += 1;
            ib += 1;
        }
    }

    ab.len().cmp(&bb.len()).then_with(|| a.cmp(b))
}

fn natural_path_cmp(a: &Path, b: &Path) -> Ordering {
    let sa = a.to_string_lossy();
    let sb = b.to_string_lossy();
    natural_cmp(&sa, &sb)
}

/// The tracks found for a list of inputs, plus the directories that had to be skipped.
#[derive(Debug, Default)]
pub struct Resolved {
    pub tracks: Vec<PathBuf>,
    /// `'<dir>': <reason>` for each directory that could not be read.
    pub skipped: Vec<String>,
}

impl Resolved {
    /// The `plim: skipping '<dir>': <reason>` line to print for each skipped directory.
    pub fn skip_notices(&self) -> Vec<String> {
        self.skipped
            .iter()
            .map(|s| format!("plim: skipping {s}"))
            .collect()
    }
}

/// Queue the audio files under `dir` in natural order. `seen` holds the real (canonical) path
/// of every directory already scanned, so a symlink loop, or a second link to the same folder,
/// is scanned once. A subdirectory that cannot be read is noted in `found.skipped` and passed
/// over; only `dir` itself failing is an error.
fn scan_dir(dir: &Path, seen: &mut HashSet<PathBuf>, found: &mut Resolved) -> io::Result<()> {
    if !seen.insert(dir.canonicalize()?) {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|res| res.ok().map(|entry| entry.path()))
        .collect();

    entries.sort_by(|a, b| natural_path_cmp(a, b));

    for entry in entries {
        if entry.is_dir() {
            // Skip hidden directories like `.git` or `.Spotlight-V100`
            let is_hidden = entry
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with('.'))
                .unwrap_or(false);
            if !is_hidden {
                scan_subdir(&entry, seen, found);
            }
        } else if entry.is_file() && is_audio_file(&entry) {
            found.tracks.push(entry);
        }
    }

    Ok(())
}

/// Scan a directory that was found rather than named: if it cannot be read, note it and go on.
fn scan_subdir(dir: &Path, seen: &mut HashSet<PathBuf>, found: &mut Resolved) {
    if let Err(e) = scan_dir(dir, seen, found) {
        found.skipped.push(format!("'{}': {e}", dir.display()));
    }
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

/// Resolve CLI input arguments (files, directories, and glob patterns) into an ordered track list.
/// A named file is queued whatever its extension; directories contribute only audio files.
pub fn resolve_inputs(inputs: &[String]) -> Result<Resolved, String> {
    let mut found = Resolved::default();

    for raw in inputs {
        // Each argument is its own walk: naming the same folder twice still queues it twice.
        let mut seen = HashSet::new();
        let path = Path::new(raw);
        if path.exists() {
            if path.is_dir() {
                scan_dir(path, &mut seen, &mut found)
                    .map_err(|e| format!("failed to read directory '{}': {e}", path.display()))?;
            } else if path.is_file() {
                found.tracks.push(path.to_path_buf());
            }
        } else if has_glob_meta(raw) {
            let mut matched: Vec<PathBuf> = glob::glob(raw)
                .map_err(|e| format!("invalid glob pattern '{raw}': {e}"))?
                .filter_map(Result::ok)
                .collect();
            matched.sort_by(|a, b| natural_path_cmp(a, b));

            if matched.is_empty() {
                return Err(format!("no files matched pattern '{raw}'"));
            }

            for m in matched {
                if m.is_dir() {
                    scan_subdir(&m, &mut seen, &mut found);
                } else if m.is_file() {
                    found.tracks.push(m);
                }
            }
        } else {
            return Err(format!("file or directory not found: '{raw}'"));
        }
    }

    if found.tracks.is_empty() {
        // When unreadable directories are why nothing was found, say which.
        let mut err = "no supported audio files found".to_string();
        if let Some(first) = found.skipped.first() {
            err.push_str(&format!("; could not read {first}"));
            if found.skipped.len() > 1 {
                err.push_str(&format!(" and {} more", found.skipped.len() - 1));
            }
        }
        return Err(err);
    }

    Ok(found)
}

/// Simple, deterministic-when-seeded Fisher-Yates shuffle using SplitMix64 (zero extra crates).
pub fn shuffle_with_seed<T>(slice: &mut [T], mut seed: u64) {
    if slice.len() <= 1 {
        return;
    }
    if seed == 0 {
        seed = 0x9E37_79B9_7F4A_7C15;
    }

    let mut next_u64 = || {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    for i in (1..slice.len()).rev() {
        let j = (next_u64() as usize) % (i + 1);
        slice.swap(i, j);
    }
}

pub fn shuffle<T>(slice: &mut [T]) {
    let time_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(time_nanos);
    hasher.write_usize(slice.len());
    let seed = hasher.finish() ^ time_nanos.rotate_left(17);
    shuffle_with_seed(slice, seed);
}

/// Queue state manager supporting next/previous navigation and optional looping.
#[derive(Debug, Clone)]
pub struct Playlist {
    tracks: Vec<PathBuf>,
    index: usize,
    loop_playlist: bool,
}

impl Playlist {
    pub fn new(mut tracks: Vec<PathBuf>, do_shuffle: bool, loop_playlist: bool) -> Self {
        if do_shuffle {
            shuffle(&mut tracks);
        }
        Self {
            tracks,
            index: 0,
            loop_playlist,
        }
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn is_looping(&self) -> bool {
        self.loop_playlist
    }

    pub fn tracks(&self) -> &[PathBuf] {
        &self.tracks
    }

    pub fn current(&self) -> Option<&Path> {
        self.tracks.get(self.index).map(PathBuf::as_path)
    }

    /// Jump directly to a 0-based track index.
    pub fn jump(&mut self, index: usize) -> Result<(), String> {
        if index >= self.tracks.len() {
            return Err(format!(
                "track index {index} out of range (queue length is {})",
                self.tracks.len()
            ));
        }
        self.index = index;
        Ok(())
    }

    /// Append tracks to the end of the active queue.
    pub fn append(&mut self, new_tracks: Vec<PathBuf>) {
        self.tracks.extend(new_tracks);
    }

    /// Replace the active queue and reset index to 0.
    pub fn replace(&mut self, new_tracks: Vec<PathBuf>) {
        self.tracks = new_tracks;
        self.index = 0;
    }

    /// Advance to the next track. Returns `true` if a track is selected, `false` if playback ended.
    pub fn advance_next(&mut self) -> bool {
        let next = self.peek_next().map(|(index, _)| index);
        if let Some(index) = next {
            self.index = index;
        }
        next.is_some()
    }

    /// The track that plays after the current one, and its index.
    pub fn peek_next(&self) -> Option<(usize, &Path)> {
        let index = match self.index + 1 {
            next if next < self.tracks.len() => next,
            _ if self.loop_playlist => 0,
            _ => return None,
        };
        Some((index, self.tracks.get(index)?))
    }

    /// Move to the previous track. If at track 0 without looping, stays on track 0 (restarts it).
    pub fn move_prev(&mut self) -> bool {
        if self.tracks.is_empty() {
            return false;
        }
        if self.index > 0 {
            self.index -= 1;
            true
        } else if self.loop_playlist {
            self.index = self.tracks.len() - 1;
            true
        } else {
            // Stay at index 0 to restart the first track.
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_flags_and_defaults() {
        let args = Args::try_parse_from(["plim", "song.mp3"]).unwrap();
        assert_eq!(args.inputs, vec!["song.mp3"]);
        assert_eq!(args.cover_mode(), CoverMode::Terminal);
        assert!(!args.shuffle);
        assert!(!args.loop_playback);
        assert_eq!(args.volume, 100);
        assert_eq!(args.start, None);
    }

    #[test]
    fn parse_cli_all_flags() {
        let args = Args::try_parse_from([
            "plim",
            "--cover=window",
            "--shuffle",
            "--loop",
            "--volume",
            "125",
            "--start",
            "01:30",
            "a.flac",
            "b.ogg",
        ])
        .unwrap();
        assert_eq!(args.cover_mode(), CoverMode::Window);
        assert!(args.shuffle);
        assert!(args.loop_playback);
        assert_eq!(args.volume, 125);
        assert_eq!(args.start, Some(90.0));
        assert_eq!(args.inputs, vec!["a.flac", "b.ogg"]);
    }

    #[test]
    fn info_rejects_playback_flags_but_not_their_defaults() {
        for ok in [
            &["plim", "--info", "a.mp3"][..],
            &["plim", "--info", "-q", "--", "-a.mp3"],
            &["plim", "-Q", "--info", "a.mp3"],
        ] {
            assert!(Args::try_parse_from(ok).unwrap().info, "{ok:?}");
        }
        for flag in [
            "--shuffle",
            "--loop",
            "--volume=50",
            "--start=5",
            "--cover=none",
            "--no-cover",
            "--graphics=kitty",
            "--ipc=/tmp/x.sock",
            "--no-ipc",
            "--stdio-ipc",
        ] {
            let err = Args::try_parse_from(["plim", "--info", flag, "a.mp3"]).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{flag}"
            );
        }
    }

    #[test]
    fn no_cover_and_stdio_ipc_override_cover_mode() {
        let args = Args::try_parse_from(["plim", "--cover=window", "--no-cover", "a.mp3"]).unwrap();
        assert_eq!(args.cover_mode(), CoverMode::None);
        // stdout carries JSON in --stdio-ipc, so inline art is off; the window is kept.
        let stdio = Args::try_parse_from(["plim", "--stdio-ipc", "a.mp3"]).unwrap();
        assert_eq!(stdio.cover_mode(), CoverMode::None);
        let stdio_win =
            Args::try_parse_from(["plim", "--stdio-ipc", "--cover=window", "a.mp3"]).unwrap();
        assert_eq!(stdio_win.cover_mode(), CoverMode::Window);
    }

    #[test]
    fn graphics_mode_applies_only_to_inline_cover() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["plim"];
            argv.extend_from_slice(extra);
            argv.push("a.mp3");
            Args::try_parse_from(argv).unwrap().graphics_mode()
        };
        assert_eq!(parse(&[]), Some(GraphicsMode::Auto));
        assert_eq!(parse(&["--graphics", "probe"]), Some(GraphicsMode::Probe));
        assert_eq!(parse(&["--graphics=iterm2"]), Some(GraphicsMode::Iterm2));
        // No inline art, so nothing to choose and nothing to probe.
        assert_eq!(parse(&["--graphics", "probe", "--cover=window"]), None);
        assert_eq!(parse(&["--graphics", "kitty", "--no-cover"]), None);
        assert_eq!(parse(&["--graphics", "probe", "--stdio-ipc"]), None);
    }

    #[test]
    fn inline_cover_only_in_normal_view_but_window_in_every_view() {
        use OutputVerbosity::*;
        for view in [Normal, Minimal, SuperMinimal] {
            assert_eq!(CoverMode::Terminal.shows_cover(view), view == Normal);
            assert!(CoverMode::Window.shows_cover(view));
            assert!(!CoverMode::None.shows_cover(view));
        }
    }

    #[test]
    fn minimal_and_super_minimal_flags() {
        let normal = Args::try_parse_from(["plim", "a.mp3"]).unwrap();
        assert_eq!(normal.output_verbosity(), OutputVerbosity::Normal);

        let minimal = Args::try_parse_from(["plim", "--minimal", "a.mp3"]).unwrap();
        assert_eq!(minimal.output_verbosity(), OutputVerbosity::Minimal);

        let quiet = Args::try_parse_from(["plim", "-q", "a.mp3"]).unwrap();
        assert_eq!(quiet.output_verbosity(), OutputVerbosity::Minimal);

        let super_min = Args::try_parse_from(["plim", "--super-minimal", "a.mp3"]).unwrap();
        assert_eq!(super_min.output_verbosity(), OutputVerbosity::SuperMinimal);

        let single_with_win =
            Args::try_parse_from(["plim", "-Q", "--cover=window", "a.mp3"]).unwrap();
        assert_eq!(
            single_with_win.output_verbosity(),
            OutputVerbosity::SuperMinimal
        );
        assert_eq!(single_with_win.cover_mode(), CoverMode::Window);
    }

    #[test]
    fn volume_out_of_range_rejected() {
        assert!(Args::try_parse_from(["plim", "--volume", "151", "a.mp3"]).is_err());
    }

    #[test]
    fn start_time_formats() {
        assert_eq!(parse_start_time("45").unwrap(), 45.0);
        assert_eq!(parse_start_time("45.5").unwrap(), 45.5);
        assert_eq!(parse_start_time("2:05").unwrap(), 125.0);
        assert_eq!(parse_start_time("01:02:03.5").unwrap(), 3723.5);
        assert!(parse_start_time("-5").is_err());
        assert!(parse_start_time("1:60").is_err());
        assert!(parse_start_time("abc").is_err());
    }

    #[test]
    fn natural_sorting_order() {
        let mut names = vec![
            "10 - Finale.flac",
            "2 - Second.flac",
            "1 - Intro.flac",
            "11 - Bonus.flac",
        ];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            vec![
                "1 - Intro.flac",
                "2 - Second.flac",
                "10 - Finale.flac",
                "11 - Bonus.flac",
            ]
        );
    }

    #[test]
    fn playlist_navigation_without_loop() {
        let mut pl = Playlist::new(
            vec![PathBuf::from("a.mp3"), PathBuf::from("b.mp3")],
            false,
            false,
        );
        assert_eq!(pl.current(), Some(Path::new("a.mp3")));
        assert!(pl.advance_next());
        assert_eq!(pl.current(), Some(Path::new("b.mp3")));
        assert!(!pl.advance_next());
        assert!(pl.move_prev());
        assert_eq!(pl.current(), Some(Path::new("a.mp3")));
        // Prev at index 0 stays at 0 without looping
        assert!(pl.move_prev());
        assert_eq!(pl.current(), Some(Path::new("a.mp3")));
    }

    #[test]
    fn playlist_navigation_with_loop() {
        let mut pl = Playlist::new(
            vec![PathBuf::from("a.mp3"), PathBuf::from("b.mp3")],
            false,
            true,
        );
        assert!(pl.move_prev());
        assert_eq!(pl.current(), Some(Path::new("b.mp3")));
        assert!(pl.advance_next());
        assert_eq!(pl.current(), Some(Path::new("a.mp3")));
    }

    #[test]
    fn deterministic_shuffle_preserves_elements() {
        let mut items = vec![1, 2, 3, 4, 5, 6, 7, 8];
        shuffle_with_seed(&mut items, 42);
        let mut sorted = items.clone();
        sorted.sort();
        assert_eq!(sorted, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_ne!(items, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn resolve_directory_in_natural_order_and_skip_non_audio() {
        let dir = std::env::temp_dir().join(format!("plim_dir_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        for name in ["10.flac", "2.flac", "1.mp3", "notes.txt", "cover.jpg"] {
            std::fs::write(dir.join(name), b"stub").unwrap();
        }

        let resolved = resolve_inputs(&[dir.to_string_lossy().into_owned()]).unwrap();
        let names: Vec<String> = resolved
            .tracks
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["1.mp3", "2.flac", "10.flac"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh, empty temp directory unique to one test.
    #[cfg(unix)]
    fn scratch_dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("plim_{test}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn symlink_loop_scans_each_directory_once() {
        let root = scratch_dir("symlink_loop");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("a/1.mp3"), b"stub").unwrap();
        std::fs::write(root.join("b/2.mp3"), b"stub").unwrap();
        // `a/up` leads back to the root, which used to be walked again until the path grew
        // too long; `c` is a second name for `b`.
        std::os::unix::fs::symlink(&root, root.join("a/up")).unwrap();
        std::os::unix::fs::symlink(root.join("b"), root.join("c")).unwrap();

        let found = resolve_inputs(&[root.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(
            found.tracks,
            vec![root.join("a/1.mp3"), root.join("b/2.mp3")]
        );
        assert!(found.skipped.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_subdirectory_is_skipped_with_a_note() {
        use std::os::unix::fs::PermissionsExt;

        // root/2.mp3 next to root/locked/1.mp3; root/only/locked/3.mp3 alone.
        let root = scratch_dir("unreadable_subdir");
        let locked = root.join("locked");
        let only = root.join("only");
        let locked_alone = only.join("locked");
        for (dir, file) in [(&locked, "1.mp3"), (&locked_alone, "3.mp3")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(file), b"stub").unwrap();
        }
        std::fs::write(root.join("2.mp3"), b"stub").unwrap();
        let set_mode = |mode| {
            for dir in [&locked, &locked_alone] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        set_mode(0o000);

        // Root ignores directory permissions, so there is nothing to test there.
        let readable_anyway = std::fs::read_dir(&locked).is_ok();
        let with_sibling = resolve_inputs(&[root.to_string_lossy().into_owned()]);
        let alone = resolve_inputs(&[only.to_string_lossy().into_owned()]);
        set_mode(0o755);
        let _ = std::fs::remove_dir_all(&root);
        if readable_anyway {
            return;
        }

        // The rest is still queued, and each unreadable directory gets one notice.
        let found = with_sibling.unwrap();
        assert_eq!(found.tracks, vec![root.join("2.mp3")]);
        let notices = found.skip_notices();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(
            notices[0].starts_with(&format!("plim: skipping '{}': ", locked.display())),
            "{notices:?}"
        );
        // When nothing else is left, the error still says which directory was unreadable.
        let err = alone.unwrap_err();
        assert!(
            err.starts_with(&format!(
                "no supported audio files found; could not read '{}': ",
                locked_alone.display()
            )),
            "{err}"
        );
    }

    #[test]
    fn parse_ctl_subcommands() {
        let status = Args::try_parse_from(["plim", "ctl", "status"]).unwrap();
        assert!(matches!(
            status.command,
            Some(TopCommand::Ctl(CtlArgs {
                action: CtlAction::Status,
                ..
            }))
        ));

        let seek_neg =
            Args::try_parse_from(["plim", "ctl", "--pid", "4242", "seek", "-15"]).unwrap();
        match seek_neg.command {
            Some(TopCommand::Ctl(ctl)) => {
                assert_eq!(ctl.pid, Some(4242));
                assert!(
                    matches!(ctl.action, CtlAction::Seek { target: SeekSpec::Delta(d) } if (d + 15.0).abs() < 1e-6)
                );
            }
            _ => panic!("expected ctl seek"),
        }

        let vol_rel = Args::try_parse_from(["plim", "ctl", "volume", "-10"]).unwrap();
        assert!(matches!(
            vol_rel.command,
            Some(TopCommand::Ctl(CtlArgs {
                action: CtlAction::Volume {
                    value: VolumeSpec::Delta(-10)
                },
                ..
            }))
        ));

        let load = Args::try_parse_from(["plim", "ctl", "load", "a.flac", "b.mp3"]).unwrap();
        assert!(matches!(
            load.command,
            Some(TopCommand::Ctl(CtlArgs {
                action: CtlAction::Load { .. },
                ..
            }))
        ));
    }

    #[test]
    fn playlist_mutation_append_jump_replace() {
        let mut pl = Playlist::new(vec![PathBuf::from("a.mp3")], false, false);
        pl.append(vec![PathBuf::from("b.mp3"), PathBuf::from("c.mp3")]);
        assert_eq!(pl.len(), 3);
        pl.jump(2).unwrap();
        assert_eq!(pl.current(), Some(Path::new("c.mp3")));
        assert!(pl.jump(3).is_err());

        pl.replace(vec![PathBuf::from("new.flac")]);
        assert_eq!(pl.len(), 1);
        assert_eq!(pl.index(), 0);
        assert_eq!(pl.current(), Some(Path::new("new.flac")));
    }
}
