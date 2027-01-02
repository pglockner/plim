//! The tracks that follow each other through one open audio output.
//!
//! Shortly before the current track ends, the next one is opened and lined up behind it. It stays
//! a preparation until its first sample is heard, and can be withdrawn until then.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};

use rtrb::Producer;

use crate::audio::{AudioOutput, TrackClock};
use crate::cli::Playlist;
use crate::cover::{self, CoverArt};
use crate::decoder::{TrackDecoder, TrackInfo, clamp_seek_target};
use crate::feeder::{FeedControl, Feeder, Source};

/// How long before the end of a track the next one is opened.
const LOOK_AHEAD_SECS: f64 = 10.0;

/// A track that is being heard, or will be next.
pub struct Track {
    pub path: PathBuf,
    /// Its place in the queue.
    pub index: usize,
    pub info: TrackInfo,
    /// `None` inside means that there is no cover; outside, that nobody has looked for one yet.
    pub cover: Option<Option<CoverArt>>,
    pub clock: Arc<TrackClock>,
}

impl Track {
    /// The cover, looked for when it is first wanted.
    pub fn load_cover(&mut self) -> Option<&CoverArt> {
        let (path, embedded) = (&self.path, self.info.embedded_cover.as_ref());
        self.cover
            .get_or_insert_with(|| cover::load_cover_art(path, embedded))
            .as_ref()
    }
}

/// A track's file, open and ready to decode.
pub struct OpenedTrack {
    path: PathBuf,
    index: usize,
    cover: Option<Option<CoverArt>>,
    pub decoder: TrackDecoder,
}

impl OpenedTrack {
    pub fn open(path: &Path, index: usize, with_cover: bool) -> Result<Self, String> {
        let decoder = TrackDecoder::open(path)?;
        let embedded = decoder.info.embedded_cover.as_ref();
        Ok(Self {
            path: path.to_path_buf(),
            index,
            cover: with_cover.then(|| cover::load_cover_art(path, embedded)),
            decoder,
        })
    }

    fn into_parts(self, producer: Producer<f32>, clock: Arc<TrackClock>) -> (Track, Source) {
        let track = Track {
            path: self.path,
            index: self.index,
            info: self.decoder.info.clone(),
            cover: self.cover,
            clock: Arc::clone(&clock),
        };
        (track, Source::new(self.decoder, producer, clock))
    }
}

/// How far the track after the current one has come.
enum Next {
    /// Being opened on a thread of its own, since a slow disk must not hold up the keys.
    Opening(Receiver<Option<OpenedTrack>>),
    LinedUp(Box<Track>),
    /// It can't follow without a break: its file can't be read, or it needs the output opened
    /// anew. The player gets to it, and to what is wrong with it, after the current track.
    Apart,
}

pub struct Session {
    pub output: AudioOutput,
    pub track: Track,
    next: Option<Next>,
    feed_tx: Sender<FeedControl>,
    feeder: JoinHandle<()>,
}

impl Session {
    /// Start with a track; `producer` and `clock` are what the output was opened with.
    pub fn start(
        output: AudioOutput,
        opened: OpenedTrack,
        producer: Producer<f32>,
        clock: Arc<TrackClock>,
    ) -> Result<Self, String> {
        let (track, source) = opened.into_parts(producer, clock);
        let feeder = Feeder::new(source, &output.info)?;
        let (feed_tx, feed_rx) = mpsc::channel();
        Ok(Self {
            output,
            track,
            next: None,
            feed_tx,
            feeder: thread::spawn(move || feeder.run(&feed_rx)),
        })
    }

    /// Get the next track ready when the current one is about to end. Call it again and again.
    pub fn look_ahead(&mut self, playlist: &Playlist, with_cover: bool) {
        match &self.next {
            None if self.near_end() => {
                let Some((index, path)) = playlist.peek_next() else {
                    return;
                };
                let path = path.to_path_buf();
                let suits = self.output.suits();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let opened = OpenedTrack::open(&path, index, with_cover).ok();
                    let _ = tx.send(opened.filter(|o| suits(o.decoder.info.sample_rate)));
                });
                self.next = Some(Next::Opening(rx));
            }
            // After a seek back it waits there for its time.
            Some(Next::Opening(rx)) if self.near_end() => {
                self.next = Some(match rx.try_recv() {
                    Ok(Some(opened)) => {
                        let (producer, clock) = self.output.line_up();
                        let (track, source) = opened.into_parts(producer, clock);
                        let _ = self.feed_tx.send(FeedControl::Next(Box::new(source)));
                        Next::LinedUp(Box::new(track))
                    }
                    Err(TryRecvError::Empty) => return,
                    Ok(None) | Err(TryRecvError::Disconnected) => Next::Apart,
                });
            }
            _ => {}
        }
    }

    fn near_end(&self) -> bool {
        let clock = &self.track.clock;
        let duration = self.track.info.duration_secs;
        let close = duration.is_some_and(|dur| dur - clock.position_secs() <= LOOK_AHEAD_SECS);
        close || clock.is_decoded()
    }

    /// The current track has ended and the next one is already being heard.
    pub fn next_is_heard(&self) -> bool {
        matches!(&self.next, Some(Next::LinedUp(next)) if next.clock.has_started())
    }

    /// Make the next track the current one if it is already being heard, and return the one that
    /// has ended.
    pub fn follow(&mut self) -> Option<Track> {
        let heard = self.next_is_heard();
        match self.next.take_if(|_| heard)? {
            Next::LinedUp(next) => Some(std::mem::replace(&mut self.track, *next)),
            _ => None,
        }
    }

    /// Take the next track back from the output and the feeder, before the place in the current one
    /// or the queue changes. Returns `false` when it is too late: the next track is being heard.
    pub fn withdraw_next(&mut self) -> bool {
        if matches!(self.next, Some(Next::LinedUp(_))) {
            if !self.output.withdraw() {
                // The audio callback has just taken it, and says so within microseconds.
                while !self.next_is_heard() {
                    thread::yield_now();
                }
                return false;
            }
            let _ = self.feed_tx.send(FeedControl::DropNext);
            self.next = None;
        }
        true
    }

    /// Another track comes next than the one prepared. Returns `false` when it is too late.
    pub fn replace_next(&mut self) -> bool {
        let withdrawn = self.withdraw_next();
        if withdrawn {
            self.next = None;
        }
        withdrawn
    }

    /// Seek in the current track, whose next one has been withdrawn. Returns the target.
    pub fn seek(&self, target_secs: f64) -> f64 {
        let target = clamp_seek_target(target_secs, self.track.info.duration_secs);
        self.track.clock.ask_seek(target);
        let _ = self.feed_tx.send(FeedControl::Seek(target));
        target
    }

    /// Stop decoding. The output is closed by now, or about to be.
    pub fn stop(self) -> Track {
        let _ = self.feed_tx.send(FeedControl::Stop);
        let _ = self.feeder.join();
        self.track
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::audio::{Controls, Mixer, OutputInfo};
    use std::time::Duration;

    /// A queue played through everything but the sound card.
    struct Rig {
        session: Session,
        mixer: Mixer,
        playlist: Playlist,
        channels: usize,
        heard: Vec<f32>,
        /// The index of every track that has ended, and how many frames of it were heard.
        ended: Vec<(usize, usize)>,
        waits: u32,
    }

    impl Rig {
        fn new(tracks: Vec<PathBuf>, looped: bool, rate: u32, channels: usize) -> Self {
            let playlist = Playlist::new(tracks, false, looped);
            let info = OutputInfo {
                host_name: String::new(),
                device_name: String::new(),
                sample_rate: rate,
                channels,
            };
            let (output, mixer, producer, clock) =
                AudioOutput::new(info, Arc::new(Controls::new(100)), |_| true);
            let opened = OpenedTrack::open(playlist.current().unwrap(), 0, false).unwrap();
            Self {
                session: Session::start(output, opened, producer, clock).unwrap(),
                mixer,
                playlist,
                channels,
                heard: Vec::new(),
                ended: Vec::new(),
                waits: 0,
            }
        }

        /// What the player does between two keys, then one device buffer. Returns `false` once
        /// this output has nothing more to play.
        fn turn(&mut self) -> bool {
            const BUFFER: usize = 512;
            self.session.look_ahead(&self.playlist, false);
            if let Some(ended) = self.session.follow() {
                self.end(&ended.clock, ended.index);
                self.playlist.jump(self.session.track.index).unwrap();
            }
            let undecided = match self.session.next {
                None => self.session.near_end() && self.playlist.peek_next().is_some(),
                Some(Next::Opening(_)) => true,
                _ => false,
            };
            if undecided || !self.mixer.is_fed(BUFFER) {
                self.waits += 1;
                assert!(self.waits < 20_000, "nothing more comes");
                thread::sleep(Duration::from_micros(200));
                return true;
            }
            self.waits = 0;
            let mut buffer = [0.0f32; BUFFER];
            self.mixer.fill(&mut buffer);
            self.heard.extend_from_slice(&buffer);
            !self.session.track.clock.is_finished()
        }

        fn end(&mut self, clock: &TrackClock, index: usize) {
            let rate = f64::from(self.session.output.info.sample_rate);
            let frames = (clock.position_secs() * rate).round() as usize;
            self.ended.push((index, frames));
        }

        /// Play until the output has nothing more to play.
        fn play(&mut self) {
            while self.turn() {}
            let track = &self.session.track;
            let (clock, index) = (Arc::clone(&track.clock), track.index);
            self.end(&clock, index);
            let frames: usize = self.ended.iter().map(|(_, frames)| frames).sum();
            self.heard.truncate(frames * self.channels);
        }
    }

    /// Cut a tone into WAV files of these lengths.
    pub fn cut_tone(name: &str, rate: u32, lengths: &[usize]) -> Vec<PathBuf> {
        let mut at = 0;
        let cut = |(i, &length): (usize, &usize)| {
            let file = format!("plim_test_{}_{name}_{i}.wav", std::process::id());
            let path = std::env::temp_dir().join(file);
            let data_len = (length * 4) as u32;
            let mut wav = b"RIFF".to_vec();
            wav.extend((36 + data_len).to_le_bytes());
            wav.extend(b"WAVEfmt \x10\0\0\0\x03\0\x01\0"); // 32-bit float, mono
            wav.extend(rate.to_le_bytes());
            wav.extend((rate * 4).to_le_bytes());
            wav.extend(b"\x04\0\x20\0data");
            wav.extend(data_len.to_le_bytes());
            wav.extend((at..at + length).flat_map(|i| tone(i, rate).to_le_bytes()));
            at += length;
            std::fs::write(&path, wav).unwrap();
            path
        };
        lengths.iter().enumerate().map(cut).collect()
    }

    pub fn tone(i: usize, rate: u32) -> f32 {
        (0.5 * (i as f64 * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin()) as f32
    }

    fn assert_tone(heard: &[f32], from: usize, rate: u32) {
        for (i, &s) in heard.iter().enumerate() {
            let off = (s - tone(from + i, rate)).abs();
            // Nothing follows the last samples, so resampling them can only guess at it.
            let limit = if i + 200 < heard.len() { 0.01 } else { 0.05 };
            assert!(off < limit, "sample {i} of {} is off by {off}", heard.len());
        }
    }

    pub fn remove(files: &[PathBuf]) {
        for file in files {
            let _ = std::fs::remove_file(file);
        }
    }

    #[test]
    fn tracks_meet_without_a_break() {
        // At the output's own rate, and resampled on the way.
        for rate in [48_000, 44_100] {
            let files = cut_tone(&format!("join{rate}"), rate, &[30_011, 9_001, 29_989]);
            let mut rig = Rig::new(files.clone(), false, 48_000, 1);
            rig.play();
            remove(&files);
            let ends =
                [30_011, 39_012, 69_001].map(|n: usize| (n * 48_000).div_ceil(rate as usize));
            let lengths = [ends[0], ends[1] - ends[0], ends[2] - ends[1]];
            let wanted: Vec<_> = lengths.into_iter().enumerate().collect();
            assert_eq!(rig.ended, wanted, "{rate} Hz");
            assert_tone(&rig.heard, 0, 48_000);
        }
    }

    #[test]
    fn what_encoders_add_is_left_out() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        if !fixtures.exists() {
            return; // the crate as packaged for crates.io carries no fixtures
        }
        for ext in ["mp3", "m4a", "opus"] {
            let files = [1, 2]
                .map(|i| fixtures.join(format!("join-{i}.{ext}")))
                .to_vec();
            let mut rig = Rig::new(files, false, 48_000, 1);
            let duration = rig.session.track.info.duration_secs.unwrap();
            assert!(
                (duration - 11_111.0 / 48_000.0).abs() < 1e-6,
                "{ext}: {duration}"
            );
            rig.play();
            assert_eq!(rig.ended, [(0, 11_111), (1, 12_889)], "{ext}");
            let square = |(i, &s): (usize, &f32)| (s - tone(i, 48_000)).powi(2);
            let error = rig.heard.iter().enumerate().map(square).sum::<f32>() / 24_000.0;
            assert!(error.sqrt() < 0.05, "{ext}: off by {}", error.sqrt());
        }
    }

    /// Play on until the track after the current one waits in its ring buffer.
    fn play_to_lined_up(rig: &mut Rig) {
        while !matches!(rig.session.next, Some(Next::LinedUp(_))) || rig.heard.len() < 20_000 {
            assert!(rig.turn());
        }
        assert!(!rig.session.next_is_heard());
    }

    #[test]
    fn a_changed_queue_is_what_plays() {
        // With --loop, the first track is next until another one is appended.
        let files = cut_tone("changed", 48_000, &[30_000, 20_000]);
        let mut rig = Rig::new(files[..1].to_vec(), true, 48_000, 1);
        play_to_lined_up(&mut rig);
        assert!(rig.session.withdraw_next());
        assert!(!rig.session.output.withdraw(), "it is still lined up");
        rig.playlist.append(files[1..].to_vec());
        while rig.session.track.index == 0 {
            assert!(rig.turn());
        }
        while rig.session.track.index == 1 {
            assert!(rig.turn());
        }
        remove(&files);
        assert_eq!(rig.ended, [(0, 30_000), (1, 20_000)]);
        assert_tone(&rig.heard[..50_000], 0, 48_000);
    }

    #[test]
    fn seeking_back_from_a_join_plays_the_rest_again() {
        for rate in [48_000, 44_100] {
            let files = cut_tone(&format!("back{rate}"), rate, &[30_000, 20_000]);
            let mut rig = Rig::new(files.clone(), false, 48_000, 1);
            play_to_lined_up(&mut rig);
            assert!(rig.session.withdraw_next());
            rig.session.seek(0.0);
            while rig.session.track.clock.is_seeking() {
                thread::yield_now();
            }
            rig.heard.clear();
            rig.play();
            remove(&files);
            let frames = |n: usize| (n * 48_000).div_ceil(rate as usize);
            let ends = [(0, frames(30_000)), (1, frames(50_000) - frames(30_000))];
            assert_eq!(rig.ended, ends, "{rate} Hz");
            assert_tone(&rig.heard, 0, 48_000);
        }
    }

    #[test]
    fn a_seek_counts_from_the_moment_it_is_asked_for() {
        // All of the track is decoded, and the callback gets to its end before the feeder has
        // even heard of the seek.
        let files = cut_tone("late", 48_000, &[30_000]);
        let mut rig = Rig::new(files.clone(), false, 48_000, 1);
        while !rig.session.track.clock.is_decoded() {
            rig.turn();
        }
        assert!(rig.session.withdraw_next());
        rig.session.seek(0.0);
        rig.mixer.fill(&mut [0.0f32; 48_000]);
        assert!(!rig.session.track.clock.is_finished());
        rig.play();
        remove(&files);
        assert_eq!(rig.ended, [(0, 30_000)]);

        // Ten seconds from the end the next track is opened, but not once more on the way back.
        let files = cut_tone("back", 8_000, &[96_000, 8_000]);
        let mut rig = Rig::new(files.clone(), false, 48_000, 1);
        rig.session.seek(11.0);
        while !matches!(rig.session.next, Some(Next::LinedUp(_))) {
            rig.session.look_ahead(&rig.playlist, false);
            thread::yield_now();
        }
        assert!(rig.session.withdraw_next());
        rig.session.seek(0.0);
        assert_eq!(rig.session.track.clock.position_secs(), 0.0);
        for _ in 0..2 {
            rig.session.look_ahead(&rig.playlist, false);
            assert!(rig.session.next.is_none());
            while rig.session.track.clock.is_seeking() {
                thread::yield_now();
            }
        }
        remove(&files);
    }

    #[test]
    fn an_unreadable_next_file_leaves_the_current_one_alone() {
        let mut files = cut_tone("unreadable", 48_000, &[30_000, 400]);
        std::fs::write(&files[1], b"not audio").unwrap();
        files.push(files[0].clone());
        let mut rig = Rig::new(files.clone(), false, 48_000, 1);
        rig.play();
        remove(&files);
        assert_eq!(rig.ended, [(0, 30_000)]);
        assert_tone(&rig.heard, 0, 48_000);
    }
}
