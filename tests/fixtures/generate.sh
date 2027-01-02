#!/usr/bin/env bash
# Regenerates the tiny audio fixtures. Needs ffmpeg and metaflac.
# The `--info` tests (tests/info.rs) use the one-second files of digital silence, the tests of
# gapless playback (src/session.rs) the join-* files.
set -euo pipefail
cd "$(dirname "$0")"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

ff() { ffmpeg -nostdin -hide_banner -loglevel error -y "$@"; }

ff -f lavfi -i color=c=0x336699:s=8x8 -frames:v 1 "$work/cover.png"
silence() { echo -f lavfi -t 1 -i "anullsrc=r=$1:cl=mono"; }

tags=(
  -metadata artist="Fixture Band"
  -metadata album="Fixture Album"
  -metadata date=2024
  -metadata track=3
  -metadata genre=Ambient
)
art=(-map 0:a -map 1:v -c:v copy -disposition:v attached_pic -metadata:s:v comment="Cover (front)")

# ID3v2 in mp3, with a front cover.
ff $(silence 8000) -i "$work/cover.png" "${art[@]}" -c:a libmp3lame -b:a 8k \
  -id3v2_version 3 "${tags[@]}" -metadata title="MP3 Song" with-art.mp3
# Vorbis comments in flac, non-ASCII text, with a front cover.
ff $(silence 8000) -i "$work/cover.png" "${art[@]}" -c:a flac \
  "${tags[@]}" -metadata artist="Sigur Rós" -metadata title="Café ☕ 東京" with-art.flac
# Vorbis comments in Ogg Vorbis and in Ogg Opus.
ff $(silence 8000) -c:a vorbis -strict -2 -ac 2 "${tags[@]}" -metadata title="Vorbis Song" tagged.ogg
ff $(silence 48000) -c:a libopus -b:a 6k "${tags[@]}" -metadata title="Opus Song" tagged.opus
# MP4 atoms in m4a.
ff $(silence 8000) -c:a aac -b:a 8k "${tags[@]}" -metadata title="M4A Song" tagged.m4a
# No tags at all.
ff $(silence 8000) -c:a pcm_u8 -map_metadata -1 -fflags +bitexact untagged.wav
# A title carrying an escape sequence and a newline.
ff $(silence 8000) -c:a flac -metadata artist="Fixture Band" \
  -metadata title=$'Evil\x1b]0;pwned\x07 Song\x1b[2J\nSecond line' crafted.flac
# One 440 Hz tone of 24000 samples, cut after sample 11111: two files that belong together.
tone=(-f lavfi -i "aevalsrc=0.5*sin(2*PI*440*t):s=48000:d=0.5")
for codec in "mp3 libmp3lame 64k" "m4a aac 96k" "opus libopus 64k"; do
  read -r ext encoder bitrate <<<"$codec"
  args=(-c:a "$encoder" -b:a "$bitrate" -map_metadata -1 -fflags +bitexact -flags:a +bitexact)
  ff "${tone[@]}" -af atrim=end_sample=11111 "${args[@]}" "join-1.$ext"
  ff "${tone[@]}" -af atrim=start_sample=11111,asetpts=PTS-STARTPTS "${args[@]}" "join-2.$ext"
done
# ffmpeg pads flac metadata by 8 KiB; drop it.
metaflac --remove --block-type=PADDING --dont-use-padding ./*.flac
