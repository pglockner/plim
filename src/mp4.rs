//! What an MP4/M4A file says its encoder added around the audio. Symphonia 0.6 plays such a file
//! from its first packet to its last: it keeps the edit list to itself and leaves iTunes' own tag
//! uninterpreted.

use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;

/// An AAC packet, the unit encoders pad to.
const PACKET_FRAMES: u64 = 1024;

/// A file with more edits, or more boxes side by side, is not the plain case looked for here.
const MAX_EDITS: u64 = 16;
const MAX_BOXES: usize = 1000;

/// The part of a track to play, in samples, from iTunes' `iTunSMPB` tag: hexadecimal numbers, of
/// which the second to fourth are the samples added in front, those added behind, and the length.
/// `total` is the number of samples stored. A tag that doesn't add up to it describes another
/// file (tags survive editing and converting), and is ignored.
pub fn itunes_span(tag: &str, total: u64) -> Option<Range<u64>> {
    let mut fields = tag
        .split_whitespace()
        .skip(1)
        .map(|f| u64::from_str_radix(f, 16).ok());
    let (front, back, length) = (fields.next()??, fields.next()??, fields.next()??);
    let end = front.checked_add(length)?;
    let sum = end.checked_add(back)?;
    (length > 0 && end <= total && sum.abs_diff(total) <= PACKET_FRAMES).then_some(front..end)
}

/// The part of a track to play, in units of the track's own time scale, from its edit list.
/// `total` is the stored length in the same units. Only the plain case counts, one piece played
/// at normal speed: Symphonia can't play anything else either.
pub fn edit_span<R: Read + Seek>(file: &mut R, track_id: u32, total: u64) -> Option<Range<u64>> {
    let size = file.seek(SeekFrom::End(0)).ok()?;
    let moov = find(file, 0..size, b"moov")?;
    let mvhd = find(file, moov.clone(), b"mvhd")?;
    let movie_scale = time_scale(file, mvhd)?;

    let mut rest = moov;
    let trak = loop {
        let trak = find(file, rest.clone(), b"trak")?;
        rest.start = trak.end;
        let tkhd = find(file, trak.clone(), b"tkhd")?;
        // Version 1 headers have 64-bit times before the ID.
        let id_at = if is_long(file, &tkhd)? { 20 } else { 12 };
        if u32_at(file, &tkhd, id_at)? == track_id {
            break trak;
        }
    };
    let mdia = find(file, trak.clone(), b"mdia")?;
    let mdhd = find(file, mdia, b"mdhd")?;
    let track_scale = time_scale(file, mdhd)?;
    let edts = find(file, trak, b"edts")?;
    let elst = find(file, edts, b"elst")?;

    let long = is_long(file, &elst)?;
    let entry_len: u64 = if long { 20 } else { 12 };
    let entries = u64::from(u32_at(file, &elst, 4)?);
    if entries > MAX_EDITS {
        return None;
    }
    let mut span = None;
    for i in 0..entries {
        let at = 8 + i * entry_len;
        let (duration, start, rate_at) = if long {
            let start = u64_at(file, &elst, at + 8)? as i64;
            (u64_at(file, &elst, at)?, start, at + 16)
        } else {
            let start = u32_at(file, &elst, at + 4)? as i32;
            (u32_at(file, &elst, at)?.into(), start.into(), at + 8)
        };
        // A negative start is an empty edit: a pause before the audio, not a piece of it.
        let Ok(start) = u64::try_from(start) else {
            continue;
        };
        if span.is_some() || u32_at(file, &elst, rate_at)? != 0x0001_0000 {
            return None;
        }
        // The length is in the movie's time scale, often only milliseconds, so it is exact to one
        // tick of that. No length at all means up to the end.
        let tick = track_scale.div_ceil(movie_scale);
        let length = u128::from(duration) * u128::from(track_scale) / u128::from(movie_scale);
        let end = start.checked_add(u64::try_from(length).ok()?)?;
        let to_the_end = duration == 0 || end.abs_diff(total) <= tick;
        span = Some(start..if to_the_end { total } else { end.min(total) });
    }
    span.filter(|s| s.start < s.end)
}

/// The contents of the first box called `name` among those in `within`.
fn find<R: Read + Seek>(
    file: &mut R,
    mut within: Range<u64>,
    name: &[u8; 4],
) -> Option<Range<u64>> {
    for _ in 0..MAX_BOXES {
        let found: [u8; 4] = bytes_at(file, &within, 4)?;
        let (header, len) = match u32_at(file, &within, 0)? {
            0 => (8, within.end - within.start),
            1 => (16, u64_at(file, &within, 8)?),
            len => (8, u64::from(len)),
        };
        let end = within.start.checked_add(len)?;
        if len < header || end > within.end {
            return None;
        }
        if &found == name {
            return Some(within.start + header..end);
        }
        within.start = end;
    }
    None
}

/// The time scale in an `mvhd` or `mdhd` box.
fn time_scale<R: Read + Seek>(file: &mut R, header: Range<u64>) -> Option<u64> {
    let at = if is_long(file, &header)? { 20 } else { 12 };
    let scale = u32_at(file, &header, at)?;
    (scale > 0).then_some(scale.into())
}

/// Whether a box that begins with its version has 64-bit times (1) or 32-bit ones (0). No other
/// version is known.
fn is_long<R: Read + Seek>(file: &mut R, within: &Range<u64>) -> Option<bool> {
    match bytes_at(file, within, 0)? {
        [0u8] => Some(false),
        [1] => Some(true),
        _ => None,
    }
}

/// Bytes of a box, and never of what follows it.
fn bytes_at<R: Read + Seek, const N: usize>(
    file: &mut R,
    within: &Range<u64>,
    offset: u64,
) -> Option<[u8; N]> {
    let at = within.start.checked_add(offset)?;
    if at.checked_add(N as u64)? > within.end {
        return None;
    }
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(at)).ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn u32_at<R: Read + Seek>(file: &mut R, within: &Range<u64>, offset: u64) -> Option<u32> {
    bytes_at(file, within, offset).map(u32::from_be_bytes)
}

fn u64_at<R: Read + Seek>(file: &mut R, within: &Range<u64>, offset: u64) -> Option<u64> {
    bytes_at(file, within, offset).map(u64::from_be_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn itunes_tag_counts_only_when_it_fits_the_file() {
        let tag = " 00000000 00000840 0000018F 0000000000021A31 00000000 00000000";
        assert_eq!(itunes_span(tag, 140_288), Some(2112..139_889));
        // Left over from a longer or a shorter file, or cut short.
        assert_eq!(itunes_span(tag, 70_000), None);
        assert_eq!(itunes_span(tag, 300_000), None);
        assert_eq!(itunes_span(" 00000000 00000840", 140_288), None);
        assert_eq!(itunes_span(" 0 FFFFFFFFFFFFFFFF 1 1", 140_288), None);
    }

    fn atom(name: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
        let body = parts.concat();
        let mut atom = (body.len() as u32 + 8).to_be_bytes().to_vec();
        atom.extend(name);
        atom.extend(body);
        atom
    }

    /// A movie in milliseconds with one 48 kHz track, number 7, and these edits.
    fn movie(edits: &[(u32, i32)]) -> Cursor<Vec<u8>> {
        let zeros = [0; 12];
        let mut list = (edits.len() as u32).to_be_bytes().to_vec();
        for (length, start) in edits {
            list.extend(length.to_be_bytes());
            list.extend(start.to_be_bytes());
            list.extend([0, 1, 0, 0]);
        }
        let mdhd = atom(b"mdhd", &[&zeros, &48_000u32.to_be_bytes()]);
        let trak = atom(
            b"trak",
            &[
                &atom(b"tkhd", &[&zeros, &7u32.to_be_bytes()]),
                &atom(b"edts", &[&atom(b"elst", &[&[0; 4], &list])]),
                &atom(b"mdia", &[&mdhd]),
            ],
        );
        let mvhd = atom(b"mvhd", &[&zeros, &1000u32.to_be_bytes()]);
        let file = [atom(b"ftyp", &[b"M4A "]), atom(b"moov", &[&mvhd, &trak])];
        Cursor::new(file.concat())
    }

    #[test]
    fn edit_list_says_which_part_to_play() {
        // 231 ms is how the file rounds the 11111 samples behind the first 1024.
        let span = |edits: &[(u32, i32)], total| edit_span(&mut movie(edits), 7, total);
        assert_eq!(span(&[(231, 1024)], 12_135), Some(1024..12_135));
        assert_eq!(span(&[(200, 1024)], 12_135), Some(1024..10_624));
        assert_eq!(span(&[(0, 1024)], 12_135), Some(1024..12_135));
        assert_eq!(span(&[(50, -1), (231, 1024)], 12_135), Some(1024..12_135));
        // Several pieces, or none in the file, are not a gap to trim.
        assert_eq!(span(&[(100, 0), (100, 9600)], 12_135), None);
        assert_eq!(span(&[(231, 20_000)], 12_135), None);
        assert_eq!(edit_span(&mut movie(&[(231, 1024)]), 8, 12_135), None);
        assert_eq!(span(&[(50, -1); 1000], 12_135), None);
    }

    #[test]
    fn broken_boxes_say_nothing() {
        let whole = movie(&[(231, 1024)]).into_inner();
        for name in [b"mvhd", b"tkhd", b"mdhd", b"elst"] {
            let at = whole.windows(4).position(|w| w == name).unwrap();
            // A version nobody knows.
            let mut file = whole.clone();
            file[at + 4] = 2;
            assert_eq!(edit_span(&mut Cursor::new(file), 7, 12_135), None);
            // Cut short, with what the box lacks still there behind it, in another box.
            let mut file = whole.clone();
            let len = u32::from_be_bytes(file[at - 4..at].try_into().unwrap());
            let short = if name == b"elst" { len - 4 } else { 12 };
            file[at - 4..at].copy_from_slice(&short.to_be_bytes());
            if name != b"elst" {
                let rest = [(len - short).to_be_bytes(), *b"free"].concat();
                file[at + 8..at + 16].copy_from_slice(&rest);
            }
            assert_eq!(edit_span(&mut Cursor::new(file), 7, 12_135), None);
        }
    }
}
