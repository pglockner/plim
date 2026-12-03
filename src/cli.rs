use std::cmp::Ordering;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, ValueEnum};

/// Supported audio file extensions when scanning directories or globs.
const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "mp4", "aac", "alac", "wav", "wave", "aiff",
    "aif", "aifc", "mkv", "mka", "webm", "caf", "mp2", "mp1",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputVerbosity {
    /// Full mpv-style track info, tags, AO line, and status line.
    Normal,
    /// Minimal output: concise track line + live status line (no tags/AO/terminal cover).
    Minimal,
    /// Super-minimal output: single in-place status line across the entire session.
    SuperMinimal,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "plim",
    version,
    about = "A minimal, single-purpose command-line audio player"
)]
pub struct Args {
    /// Audio files, globs, or directories to play
    #[arg(required = true, value_name = "INPUT")]
    pub inputs: Vec<String>,

    /// Cover art display mode
    #[arg(long, value_enum, default_value_t = CoverMode::Terminal)]
    pub cover: CoverMode,

    /// Disable cover art display (shorthand for --cover=none)
    #[arg(long)]
    pub no_cover: bool,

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

    pub fn effective_cover_mode(&self) -> CoverMode {
        if self.no_cover {
            return CoverMode::None;
        }
        // In minimal / super-minimal modes, suppress inline terminal cover art by default
        // (while still honoring explicit --cover=window).
        if self.output_verbosity() != OutputVerbosity::Normal && self.cover == CoverMode::Terminal {
            return CoverMode::None;
        }
        self.cover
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

            match trim_a.len().cmp(&trim_b.len()).then_with(|| trim_a.cmp(trim_b)) {
                Ordering::Equal => {
                    // Preserve deterministic ordering for differing leading zeros (e.g. "01" vs "1").
                    if let ord @ (Ordering::Less | Ordering::Greater) = num_a.len().cmp(&num_b.len())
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

fn collect_dir_audio_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", dir.display()))?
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
                collect_dir_audio_files(&entry, out)?;
            }
        } else if entry.is_file() && is_audio_file(&entry) {
            out.push(entry);
        }
    }

    Ok(())
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

/// Resolve CLI input arguments (files, directories, and glob patterns) into an ordered track list.
pub fn resolve_inputs(inputs: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut tracks = Vec::new();

    for raw in inputs {
        let path = Path::new(raw);
        if path.exists() {
            if path.is_dir() {
                collect_dir_audio_files(path, &mut tracks)?;
            } else if path.is_file() {
                tracks.push(path.to_path_buf());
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
                    collect_dir_audio_files(&m, &mut tracks)?;
                } else if m.is_file() {
                    tracks.push(m);
                }
            }
        } else {
            return Err(format!("file or directory not found: '{raw}'"));
        }
    }

    if tracks.is_empty() {
        return Err("no supported audio files found".to_string());
    }

    Ok(tracks)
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

    pub fn current(&self) -> Option<&Path> {
        self.tracks.get(self.index).map(PathBuf::as_path)
    }

    /// Advance to the next track. Returns `true` if a track is selected, `false` if playback ended.
    pub fn advance_next(&mut self) -> bool {
        if self.tracks.is_empty() {
            return false;
        }
        if self.index + 1 < self.tracks.len() {
            self.index += 1;
            true
        } else if self.loop_playlist {
            self.index = 0;
            true
        } else {
            false
        }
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
        assert_eq!(args.effective_cover_mode(), CoverMode::Terminal);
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
        assert_eq!(args.effective_cover_mode(), CoverMode::Window);
        assert!(args.shuffle);
        assert!(args.loop_playback);
        assert_eq!(args.volume, 125);
        assert_eq!(args.start, Some(90.0));
        assert_eq!(args.inputs, vec!["a.flac", "b.ogg"]);
    }

    #[test]
    fn no_cover_overrides_cover_mode() {
        let args = Args::try_parse_from(["plim", "--cover=window", "--no-cover", "a.mp3"]).unwrap();
        assert_eq!(args.effective_cover_mode(), CoverMode::None);
    }

    #[test]
    fn minimal_and_super_minimal_flags() {
        let normal = Args::try_parse_from(["plim", "a.mp3"]).unwrap();
        assert_eq!(normal.output_verbosity(), OutputVerbosity::Normal);
        assert_eq!(normal.effective_cover_mode(), CoverMode::Terminal);

        let minimal = Args::try_parse_from(["plim", "--minimal", "a.mp3"]).unwrap();
        assert_eq!(minimal.output_verbosity(), OutputVerbosity::Minimal);
        assert_eq!(minimal.effective_cover_mode(), CoverMode::None);

        let quiet = Args::try_parse_from(["plim", "-q", "a.mp3"]).unwrap();
        assert_eq!(quiet.output_verbosity(), OutputVerbosity::Minimal);

        let super_min = Args::try_parse_from(["plim", "--super-minimal", "a.mp3"]).unwrap();
        assert_eq!(super_min.output_verbosity(), OutputVerbosity::SuperMinimal);
        assert_eq!(super_min.effective_cover_mode(), CoverMode::None);

        let single_with_win =
            Args::try_parse_from(["plim", "-Q", "--cover=window", "a.mp3"]).unwrap();
        assert_eq!(
            single_with_win.output_verbosity(),
            OutputVerbosity::SuperMinimal
        );
        assert_eq!(single_with_win.effective_cover_mode(), CoverMode::Window);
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
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["1.mp3", "2.flac", "10.flac"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
