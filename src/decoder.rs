use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

use symphonia::core::codecs::audio::{AudioCodecId, AudioDecoder, AudioDecoderOptions, well_known};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{
    FormatId, FormatOptions, FormatReader, SeekMode, SeekTo, Track, TrackType,
    well_known as formats,
};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{
    MetadataContainer, MetadataOptions, MetadataRevision, RawValue, StandardTag, StandardVisualKey,
    Visual, well_known as meta_well_known,
};
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, Time, TimeBase, Timestamp};
use symphonia_opus::OpusDecoder;

use crate::mp4;

/// Highest sample rate accepted from a file header (768 kHz covers every real format).
const MAX_SAMPLE_RATE: u32 = 768_000;

/// Build a shared codec registry containing all enabled Symphonia codecs plus pure-Rust Opus.
fn codec_registry() -> &'static CodecRegistry {
    static REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut registry);
        registry.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);
        registry
    })
}

#[derive(Debug, Clone, Default)]
pub struct TrackTags {
    pub artist: Option<String>,
    pub album: Option<String>,
    pub title: Option<String>,
    pub track: Option<String>,
    pub date: Option<String>,
    pub genre: Option<String>,
}

impl TrackTags {
    pub fn is_empty(&self) -> bool {
        self.artist.is_none()
            && self.album.is_none()
            && self.title.is_none()
            && self.track.is_none()
            && self.date.is_none()
            && self.genre.is_none()
    }

    /// Return present tags in canonical display order.
    pub fn entries(&self) -> Vec<(&'static str, &str)> {
        let mut out = Vec::with_capacity(6);
        if let Some(v) = &self.artist {
            out.push(("Artist", v.as_str()));
        }
        if let Some(v) = &self.album {
            out.push(("Album", v.as_str()));
        }
        if let Some(v) = &self.title {
            out.push(("Title", v.as_str()));
        }
        if let Some(v) = &self.track {
            out.push(("Track", v.as_str()));
        }
        if let Some(v) = &self.date {
            out.push(("Date", v.as_str()));
        }
        if let Some(v) = &self.genre {
            out.push(("Genre", v.as_str()));
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct EmbeddedCover {
    pub label: String,
    pub format_hint: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct TrackInfo {
    pub codec_name: String,
    pub sample_rate: u32,
    pub channels: usize,
    pub duration_secs: Option<f64>,
    pub bitrate_kbps: Option<u32>,
    pub tags: TrackTags,
    pub embedded_cover: Option<EmbeddedCover>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodeEvent {
    Samples { timestamp_secs: f64 },
    Eof,
}

/// The part of a track that is music, in samples on the time line of its packets. What an encoder
/// added before and after it is not played, and the track's own time starts where it starts.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Audible {
    start: i64,
    end: Option<i64>,
    /// Only the packets that the reader says go beyond the end are cut there. In an Ogg file, which
    /// can be several put together, the end may be another one's.
    marked: bool,
}

impl Audible {
    /// Read from what the file says about itself, or `None` when there is nothing to trim here:
    /// the file doesn't say, or the codec's decoder trims by itself (MP3, Vorbis).
    fn of(path: &Path, format: FormatId, track: &Track, tags: &[MetadataRevision]) -> Option<Self> {
        let params = track.codec_params.as_ref()?.audio()?;
        let time_base = track.time_base?;
        if time_base.numer.get() != 1 || Some(time_base.denom.get()) != params.sample_rate {
            return None;
        }
        let stored = track.num_frames.filter(|&n| n > 0);
        let marked = format == formats::FORMAT_ID_OGG;
        let (start, end) = match (format, params.codec) {
            // The last page of an Ogg stream says where the music ends, the header how much comes
            // before it.
            (formats::FORMAT_ID_OGG, well_known::CODEC_ID_OPUS) => {
                let start = track.start_ts.get().max(0);
                (start.checked_add(track.delay.unwrap_or(0).into())?, stored)
            }
            (formats::FORMAT_ID_CAF, _) if track.delay.or(track.padding).is_some() => (0, stored),
            (formats::FORMAT_ID_ISOMP4, _) => {
                // A fragmented file doesn't say how much it stores.
                let total = stored.unwrap_or(i64::MAX as u64);
                let span = itunes_gap_tag(tags)
                    .and_then(|tag| mp4::itunes_span(tag, total))
                    .or_else(|| mp4::edit_span(&mut File::open(path).ok()?, track.id, total))?;
                let end = (span.end < i64::MAX as u64).then_some(span.end);
                (i64::try_from(span.start).ok()?, end)
            }
            _ => return None,
        };
        // An end beyond all numbers is how Ogg writes that it is not known.
        let end = end.map(i64::try_from).transpose().ok()?;
        end.is_none_or(|end| start < end)
            .then_some(Self { start, end, marked })
    }

    fn length(&self) -> Option<i64> {
        self.end.map(|end| end - self.start)
    }

    /// Which of a packet's decoded samples are music.
    fn part_of(&self, packet: &Packet, frames: usize) -> Range<usize> {
        let end = self
            .end
            .filter(|_| !self.marked || packet.trim_end > Duration::ZERO);
        let within = |at: i64| {
            let ahead = at.saturating_sub(packet.pts.get());
            usize::try_from(ahead).map_or(0, |n| n.min(frames))
        };
        within(self.start)..end.map_or(frames, within)
    }

    /// No more music comes from this packet on.
    fn is_over(&self, packet: &Packet) -> bool {
        !self.marked && self.end.is_some_and(|end| packet.pts.get() >= end)
    }
}

/// iTunes' note on what its encoder added, found in the files of most Apple software.
fn itunes_gap_tag(revisions: &[MetadataRevision]) -> Option<&str> {
    let mut tags = revisions.iter().flat_map(|rev| &rev.media.tags);
    let tag = tags.find(|tag| tag.raw.key.ends_with(":iTunSMPB"))?;
    match &tag.raw.value {
        RawValue::String(text) => Some(text),
        _ => None,
    }
}

pub struct TrackDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    audible: Option<Audible>,
    pub info: TrackInfo,
}

impl TrackDecoder {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("cannot open: {e}"))?;
        let file_size = file.metadata().ok().map(|m| m.len());
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let fmt_opts = FormatOptions::default();
        let meta_opts = MetadataOptions::default();

        let mut format = symphonia::default::get_probe()
            .probe(&hint, mss, fmt_opts, meta_opts)
            .map_err(|e| format!("unsupported or unreadable audio: {e}"))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| "no audio track found".to_string())?;

        let track_id = track.id;
        let time_base = track.time_base;
        let num_frames = track.num_frames;
        let track = track.clone();

        let codec_params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| "missing audio codec parameters".to_string())?
            .clone();

        // Extract tags and visuals across all metadata revisions, prioritizing rich formats
        // (ID3v2, APEv2, Vorbis, FLAC, MP4, etc.) over legacy 30-byte-truncated ID3v1 tags.
        let mut revisions: Vec<MetadataRevision> = Vec::new();
        {
            let mut metadata = format.metadata();
            loop {
                if let Some(rev) = metadata.current() {
                    revisions.push(rev.clone());
                }
                if metadata.pop().is_none() {
                    break;
                }
            }
        }
        revisions.sort_by_key(metadata_priority);

        let mut tags = TrackTags::default();
        let mut embedded_cover: Option<EmbeddedCover> = None;
        for rev in &revisions {
            extract_tags_from_container(&rev.media, &mut tags);
            if embedded_cover.is_none() {
                embedded_cover = extract_cover_from_container(&rev.media);
            }
            for per_track in &rev.per_track {
                if per_track.track_id == u64::from(track_id) {
                    extract_tags_from_container(&per_track.metadata, &mut tags);
                    if embedded_cover.is_none() {
                        embedded_cover = extract_cover_from_container(&per_track.metadata);
                    }
                }
            }
        }

        let sample_rate = codec_params
            .sample_rate
            .ok_or_else(|| "unknown sample rate".to_string())?;
        // A crafted header can claim any rate; the resampler sizes its buffers from it.
        if !(1..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(format!(
                "unsupported sample rate {sample_rate} Hz (max {MAX_SAMPLE_RATE} Hz)"
            ));
        }

        let channels = codec_params
            .channels
            .as_ref()
            .map(|c| c.count())
            .unwrap_or(2);

        let codec_name = codec_display_name(codec_params.codec);

        let audible = Audible::of(path, format.format_info().format, &track, &revisions);
        let num_frames = match audible.as_ref().and_then(Audible::length) {
            Some(length) => u64::try_from(length).ok(),
            None => num_frames,
        };

        let duration_secs = match (num_frames, time_base) {
            (Some(frames), Some(tb)) => Timestamp::try_from(frames)
                .ok()
                .and_then(|ts| tb.calc_time(ts))
                .map(|t| t.as_secs_f64())
                .or(if sample_rate > 0 {
                    Some(frames as f64 / sample_rate as f64)
                } else {
                    None
                }),
            (Some(frames), None) if sample_rate > 0 => Some(frames as f64 / sample_rate as f64),
            _ => None,
        };

        let bitrate_kbps = match (file_size, duration_secs) {
            (Some(bytes), Some(dur)) if dur > 0.1 => {
                // Subtract embedded artwork size for a cleaner average audio bitrate estimate.
                let cover_bytes = embedded_cover
                    .as_ref()
                    .map(|c| c.data.len() as u64)
                    .unwrap_or(0);
                let audio_bytes = bytes.saturating_sub(cover_bytes);
                let kbps = ((audio_bytes as f64 * 8.0) / dur / 1000.0).round() as u32;
                if kbps > 0 { Some(kbps) } else { None }
            }
            _ => None,
        };

        let decoder = codec_registry()
            .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
            .map_err(|e| format!("cannot initialize decoder: {e}"))?;

        let info = TrackInfo {
            codec_name,
            sample_rate,
            channels,
            duration_secs,
            bitrate_kbps,
            tags,
            embedded_cover,
        };

        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            audible,
            info,
        })
    }

    /// Decode the next packet belonging to the audio track into interleaved `f32` samples.
    pub fn decode_next(&mut self, out: &mut Vec<f32>) -> Result<DecodeEvent, String> {
        out.clear();

        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(DecodeEvent::Eof),
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(DecodeEvent::Eof);
                }
                Err(SymphoniaError::ResetRequired) => {
                    // Another stream follows in the same file, and begins and ends elsewhere.
                    self.audible = None;
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(format!("demux error: {err}")),
            };

            if packet.track_id != self.track_id {
                continue;
            }

            let pts = packet.pts;
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    decoded.copy_to_vec_interleaved(out);
                    let mut first = pts;
                    if let Some(audible) = &self.audible {
                        if audible.is_over(&packet) {
                            return Ok(DecodeEvent::Eof);
                        }
                        let part = audible.part_of(&packet, frames);
                        if part.is_empty() {
                            continue;
                        }
                        let channels = out.len() / frames;
                        out.truncate(part.end * channels);
                        out.drain(..part.start * channels);
                        first = Timestamp::new(pts.get().saturating_add(part.start as i64));
                    }
                    let timestamp_secs = self.track_time(first).unwrap_or(0.0);
                    return Ok(DecodeEvent::Samples { timestamp_secs });
                }
                Err(SymphoniaError::DecodeError(_)) => {
                    // Skip corrupt frame and continue playback like mpv.
                    continue;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(format!("decode error: {err}")),
            }
        }
    }

    /// Seek to an absolute timestamp in seconds, returning the actual landed timestamp.
    pub fn seek(&mut self, target_secs: f64) -> Result<f64, String> {
        let clamped = clamp_seek_target(target_secs, self.info.duration_secs);
        let time = Time::try_from_secs_f64(clamped + self.start_secs())
            .ok_or_else(|| format!("invalid seek timestamp: {clamped}"))?;

        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| format!("seek failed: {e}"))?;

        self.decoder.reset();

        Ok(self.track_time(seeked.actual_ts).unwrap_or(clamped))
    }

    /// Where the music starts on the time line of the packets.
    fn start_secs(&self) -> f64 {
        let start = self.audible.map_or(0, |audible| audible.start);
        start as f64 / f64::from(self.info.sample_rate)
    }

    /// A packet's time in seconds from where the music starts.
    fn track_time(&self, ts: Timestamp) -> Option<f64> {
        let time = self.time_base?.calc_time(ts)?;
        Some((time.as_secs_f64() - self.start_secs()).max(0.0))
    }
}

/// Clamp a seek target into `[0.0, duration - 0.1]` when duration is known.
pub fn clamp_seek_target(target_secs: f64, duration_secs: Option<f64>) -> f64 {
    let non_neg = target_secs.max(0.0);
    match duration_secs {
        Some(dur) if dur > 0.2 => non_neg.min((dur - 0.1).max(0.0)),
        Some(dur) => non_neg.min(dur.max(0.0)),
        None => non_neg,
    }
}

fn codec_display_name(codec: AudioCodecId) -> String {
    match codec {
        well_known::CODEC_ID_MP3 => "mp3".to_string(),
        well_known::CODEC_ID_MP2 => "mp2".to_string(),
        well_known::CODEC_ID_MP1 => "mp1".to_string(),
        well_known::CODEC_ID_FLAC => "flac".to_string(),
        well_known::CODEC_ID_VORBIS => "vorbis".to_string(),
        well_known::CODEC_ID_OPUS => "opus".to_string(),
        well_known::CODEC_ID_AAC => "aac".to_string(),
        well_known::CODEC_ID_ALAC => "alac".to_string(),
        well_known::CODEC_ID_PCM_S16LE
        | well_known::CODEC_ID_PCM_S16BE
        | well_known::CODEC_ID_PCM_S24LE
        | well_known::CODEC_ID_PCM_S24BE
        | well_known::CODEC_ID_PCM_S32LE
        | well_known::CODEC_ID_PCM_S32BE
        | well_known::CODEC_ID_PCM_F32LE
        | well_known::CODEC_ID_PCM_F32BE
        | well_known::CODEC_ID_PCM_F64LE
        | well_known::CODEC_ID_PCM_F64BE
        | well_known::CODEC_ID_PCM_U8 => "pcm".to_string(),
        _ => "audio".to_string(),
    }
}

fn metadata_priority(rev: &MetadataRevision) -> u8 {
    match rev.info.metadata {
        // ID3v1 truncates title/artist/album to 30 bytes — always use it only as a last fallback.
        meta_well_known::METADATA_ID_ID3V1 => 2,
        meta_well_known::METADATA_ID_APEV1 => 1,
        _ => 0,
    }
}

fn extract_tags_from_container(container: &MetadataContainer, tags: &mut TrackTags) {
    for tag in &container.tags {
        let Some(std_tag) = &tag.std else {
            continue;
        };
        match std_tag {
            StandardTag::Artist(v) if tags.artist.is_none() => {
                set_non_empty(&mut tags.artist, v.to_string());
            }
            StandardTag::AlbumArtist(v) if tags.artist.is_none() => {
                set_non_empty(&mut tags.artist, v.to_string());
            }
            StandardTag::Album(v) if tags.album.is_none() => {
                set_non_empty(&mut tags.album, v.to_string());
            }
            StandardTag::TrackTitle(v) if tags.title.is_none() => {
                set_non_empty(&mut tags.title, v.to_string());
            }
            StandardTag::TrackNumber(v) if tags.track.is_none() => {
                set_non_empty(&mut tags.track, v.to_string());
            }
            StandardTag::ReleaseDate(v)
            | StandardTag::OriginalReleaseDate(v)
            | StandardTag::RecordingDate(v)
                if tags.date.is_none() =>
            {
                set_non_empty(&mut tags.date, v.to_string());
            }
            StandardTag::ReleaseYear(y)
            | StandardTag::OriginalReleaseYear(y)
            | StandardTag::RecordingYear(y)
                if tags.date.is_none() =>
            {
                set_non_empty(&mut tags.date, y.to_string());
            }
            StandardTag::Genre(v) if tags.genre.is_none() => {
                set_non_empty(&mut tags.genre, v.to_string());
            }
            _ => {}
        }
    }
}

/// Store a tag value, sanitized for the terminal (tags are untrusted file content).
fn set_non_empty(slot: &mut Option<String>, val: String) {
    let clean = crate::ui::sanitize(&val);
    let trimmed = clean.trim();
    if !trimmed.is_empty() {
        *slot = Some(trimmed.to_string());
    }
}

fn extract_cover_from_container(container: &MetadataContainer) -> Option<EmbeddedCover> {
    let visuals = &container.visuals;
    if visuals.is_empty() {
        return None;
    }

    let chosen: &Visual = visuals
        .iter()
        .find(|v| v.usage == Some(StandardVisualKey::FrontCover))
        .unwrap_or(&visuals[0]);

    if chosen.data.is_empty() {
        return None;
    }

    let label = match chosen.usage {
        Some(StandardVisualKey::FrontCover) => "Cover (front)".to_string(),
        Some(StandardVisualKey::BackCover) => "Cover (back)".to_string(),
        Some(other) => format!("{other:?}"),
        None => "Cover (front)".to_string(),
    };

    let format_hint = chosen
        .media_type
        .as_deref()
        .map(short_media_type)
        .unwrap_or_else(|| "image".to_string());

    Some(EmbeddedCover {
        label,
        format_hint,
        data: chosen.data.to_vec(),
    })
}

fn short_media_type(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("jpeg") || lower.contains("jpg") {
        "jpeg".to_string()
    } else if lower.contains("png") {
        "png".to_string()
    } else if lower.contains("webp") {
        "webp".to_string()
    } else if lower.contains("gif") {
        "gif".to_string()
    } else if lower.contains("bmp") {
        "bmp".to_string()
    } else {
        crate::ui::sanitize(lower.trim_start_matches("image/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Generate a minimal stereo 16-bit PCM WAV file containing a 440 Hz sine wave, preceded by
    /// `prefix` (such as an ID3v2 tag).
    fn write_test_wav(path: &Path, sample_rate: u32, num_frames: u32, prefix: &[u8]) {
        let channels: u16 = 2;
        let bits_per_sample: u16 = 16;
        let data_bytes = num_frames * u32::from(channels) * u32::from(bits_per_sample / 8);
        let byte_rate = sample_rate.wrapping_mul(u32::from(channels * (bits_per_sample / 8)));
        let block_align = channels * (bits_per_sample / 8);

        let mut f = File::create(path).unwrap();
        f.write_all(prefix).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();

        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        f.write_all(&block_align.to_le_bytes()).unwrap();
        f.write_all(&bits_per_sample.to_le_bytes()).unwrap();

        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();

        for i in 0..num_frames {
            let t = i as f32 / sample_rate as f32;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let pcm = (s * 16_000.0) as i16;
            f.write_all(&pcm.to_le_bytes()).unwrap();
            f.write_all(&pcm.to_le_bytes()).unwrap();
        }
    }

    /// An ID3v2.4 tag with UTF-8 text frames.
    fn id3_tag(frames: &[(&[u8; 4], &str)]) -> Vec<u8> {
        let syncsafe = |n: usize| (0..4).rev().map(move |i| ((n >> (7 * i)) & 0x7f) as u8);
        let mut body = Vec::new();
        for (id, text) in frames {
            body.extend_from_slice(*id);
            body.extend(syncsafe(text.len() + 1));
            body.extend_from_slice(&[0, 0, 3]); // flags, then encoding 3 (UTF-8)
            body.extend_from_slice(text.as_bytes());
        }
        let mut tag = b"ID3\x04\x00\x00".to_vec();
        tag.extend(syncsafe(body.len()));
        tag.extend_from_slice(&body);
        tag
    }

    #[test]
    fn crafted_tags_cannot_reach_the_terminal() {
        let tmp_path =
            std::env::temp_dir().join(format!("plim_test_{}_esc.wav", std::process::id()));
        let id3 = id3_tag(&[
            (b"TIT2", "\x1b]0;pwned\x07Song\x1b[2J"),
            (b"TPE1", "\x1b[31mBand\x1b[0m\u{9b}2J\n"),
        ]);
        write_test_wav(&tmp_path, 44_100, 100, &id3);

        let decoder = TrackDecoder::open(&tmp_path).expect("open tagged wav");
        let _ = std::fs::remove_file(&tmp_path);
        let tags = &decoder.info.tags;
        assert_eq!(tags.title.as_deref(), Some("Song"));
        assert_eq!(tags.artist.as_deref(), Some("Band"));

        let line = crate::view::title_line(&tmp_path, &decoder.info, 0, 1, crate::view::Term::Dumb);
        assert_eq!(line, "♪  Band - Song");

        // `--info` adds its own styles on a color terminal, and nothing from the tags.
        let info = |term| crate::view::info(&tmp_path, &decoder.info, term);
        let styled = info(crate::view::Term::Color);
        assert!(styled.contains("\x1b[1;3mSong\x1b[0m"), "{styled:?}");
        for out in [styled, info(crate::view::Term::Mono)] {
            for injected in ["pwned", "\x1b]", "\x1b[2J", "\x1b[31m", "\x07", "\u{9b}"] {
                assert!(!out.contains(injected), "{injected:?} in {out:?}");
            }
        }
    }

    #[test]
    fn info_shows_id3_tags_in_wav() {
        let tmp_path =
            std::env::temp_dir().join(format!("plim_test_{}_info.wav", std::process::id()));
        let id3 = id3_tag(&[(b"TIT2", "Wave Song"), (b"TPE1", "Wave Band")]);
        write_test_wav(&tmp_path, 44_100, 44_100, &id3);

        let decoder = TrackDecoder::open(&tmp_path).expect("open tagged wav");
        let _ = std::fs::remove_file(&tmp_path);
        let out = crate::view::info(&tmp_path, &decoder.info, crate::view::Term::Dumb);
        assert!(out.starts_with("♪  Wave Band - Wave Song\n● Audio  (pcm 2ch 44100 Hz "));
        assert!(out.ends_with(
            "● Duration  00:00:01\nFile tags:\n  Artist: Wave Band\n  Title: Wave Song\n"
        ));
    }

    #[test]
    fn absurd_sample_rate_is_rejected_before_allocating() {
        let tmp_path =
            std::env::temp_dir().join(format!("plim_test_{}_rate.wav", std::process::id()));
        write_test_wav(&tmp_path, 4_000_000_000, 10, &[]);
        let result = TrackDecoder::open(&tmp_path);
        let _ = std::fs::remove_file(&tmp_path);
        let err = result.err().expect("a 4 GHz header must be refused");
        assert!(err.contains("sample rate"), "unexpected error: {err}");
    }

    /// Put a page of an Ogg file's checksum right.
    fn seal(page: &mut [u8]) {
        page[22..26].fill(0);
        let crc = page.iter().fold(0u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte) << 24, |crc, _| {
                (crc << 1) ^ if crc >> 31 == 1 { 0x04C1_1DB7 } else { 0 }
            })
        });
        page[22..26].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn an_opus_file_that_says_nonsense_is_played_as_it_is() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        if !fixtures.exists() {
            return; // the crate as packaged for crates.io carries no fixtures
        }
        // Each is a page for the header, one for the tags and one for all of the audio.
        const AUDIO: usize = 121;
        let [one, two] = [1, 2].map(|i| fixtures.join(format!("join-{i}.opus")));
        let [one, two] = [one, two].map(|path| std::fs::read(path).unwrap());
        let played = |name: &str, file: &[u8]| {
            let name = format!("plim_test_{}_{name}.opus", std::process::id());
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, file).unwrap();
            let mut decoder = TrackDecoder::open(&path).unwrap();
            let (mut samples, mut frames) = (Vec::new(), 0);
            while let DecodeEvent::Samples { .. } = decoder.decode_next(&mut samples).unwrap() {
                frames += samples.len();
            }
            let _ = std::fs::remove_file(&path);
            frames
        };
        assert_eq!(played("whole", &one), 11_111);

        // The end is not known.
        let mut file = one.clone();
        file[AUDIO + 6..AUDIO + 14].fill(0xFF);
        seal(&mut file[AUDIO..]);
        assert_eq!(played("unknown", &file), 12 * 960);

        // One file behind another, as `cat` puts them, the longer one last or first.
        assert_eq!(
            played("chain", &[&one[..], &two].concat()),
            11_111 + 14 * 960
        );
        assert_eq!(
            played("chain2", &[&two[..], &one].concat()),
            12_889 + 12 * 960
        );

        // The start lies beyond all numbers: two pages that end there, and the most to leave out.
        let mut file = one.clone();
        file[28 + 10..28 + 12].fill(0xFF);
        seal(&mut file[..47]);
        file[AUDIO + 6..AUDIO + 14].copy_from_slice(&i64::MAX.to_le_bytes());
        let mut last = file[AUDIO..].to_vec();
        last[18] += 1;
        seal(&mut last);
        file[AUDIO + 5] = 0;
        seal(&mut file[AUDIO..]);
        assert_eq!(played("beyond", &[file, last].concat()), 2 * 12 * 960);
    }

    #[test]
    fn decode_and_seek_generated_wav() {
        let tmp_path = std::env::temp_dir().join(format!(
            "plim_test_{}_{}.wav",
            std::process::id(),
            "decode_seek"
        ));
        write_test_wav(&tmp_path, 44_100, 22_050, &[]);

        let mut decoder = TrackDecoder::open(&tmp_path).expect("open wav");
        assert_eq!(decoder.info.codec_name, "pcm");
        assert_eq!(decoder.info.sample_rate, 44_100);
        assert_eq!(decoder.info.channels, 2);
        let dur = decoder.info.duration_secs.expect("duration present");
        assert!((dur - 0.5).abs() < 0.02, "unexpected duration {dur}");

        let mut buf = Vec::new();
        let mut total_samples = 0usize;
        let mut peak = 0.0f32;
        while let DecodeEvent::Samples { .. } = decoder.decode_next(&mut buf).expect("decode") {
            total_samples += buf.len();
            for &s in &buf {
                peak = peak.max(s.abs());
            }
        }
        assert!(
            total_samples >= 44_100,
            "expected ~44100 interleaved samples"
        );
        assert!(peak > 0.3 && peak < 0.7, "unexpected sine amplitude {peak}");

        // Seek back to 0.25s and verify decoding resumes cleanly
        let landed = decoder.seek(0.25).expect("seek");
        assert!((landed - 0.25).abs() < 0.05, "unexpected seek pos {landed}");
        match decoder.decode_next(&mut buf).expect("decode after seek") {
            DecodeEvent::Samples { .. } => assert!(!buf.is_empty()),
            DecodeEvent::Eof => panic!("unexpected EOF right after seeking to 0.25s"),
        }

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn seek_clamping() {
        assert_eq!(clamp_seek_target(-10.0, Some(100.0)), 0.0);
        assert_eq!(clamp_seek_target(50.0, Some(100.0)), 50.0);
        assert!((clamp_seek_target(120.0, Some(100.0)) - 99.9).abs() < 1e-6);
        assert_eq!(clamp_seek_target(120.0, None), 120.0);
    }
}
