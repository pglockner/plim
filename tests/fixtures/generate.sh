#!/usr/bin/env bash
# Regenerates the tiny silent audio fixtures used by the `--info` tests (tests/info.rs).
# Needs ffmpeg and metaflac. Every file is one second of digital silence.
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
# ffmpeg pads flac metadata by 8 KiB; drop it.
metaflac --remove --block-type=PADDING --dont-use-padding ./*.flac
