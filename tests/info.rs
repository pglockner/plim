//! `plim --info` run as a program on the files in `tests/fixtures`. Stdout is a pipe here, so the
//! output is the plain-text form. The published crate leaves this folder out.

use std::path::Path;
use std::process::Command;

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// `(stdout, stderr, exit status 0)` for `plim --info` on fixtures or raw paths.
fn info(inputs: &[String]) -> (String, String, bool) {
    let run = Command::new(env!("CARGO_BIN_EXE_plim"))
        .arg("--info")
        .args(inputs)
        .output()
        .unwrap();
    (
        String::from_utf8(run.stdout).unwrap(),
        String::from_utf8(run.stderr).unwrap(),
        run.status.success(),
    )
}

fn info_of(name: &str) -> String {
    let (out, err, ok) = info(&[fixture(name)]);
    assert!(ok && err.is_empty(), "{name}: {err}");
    out
}

// Wav is covered in `decoder::tests::info_shows_id3_tags_in_wav`: symphonia 0.6.1 drops RIFF
// INFO tags, so only a leading ID3v2 block gives a wav tags.
#[test]
fn tags_from_each_container_family() {
    for (name, codec, title) in [
        ("with-art.mp3", "mp3", "MP3 Song"),
        ("tagged.ogg", "vorbis", "Vorbis Song"),
        ("tagged.opus", "opus", "Opus Song"),
        ("tagged.m4a", "aac", "M4A Song"),
    ] {
        let out = info_of(name);
        assert!(
            out.starts_with(&format!("♪  Fixture Band - {title}\n")),
            "{name}: {out}"
        );
        assert!(
            out.contains(&format!("● Audio  ({codec} ")),
            "{name}: {out}"
        );
        assert!(out.contains("● Duration  00:00:01\n"), "{name}: {out}");
        for tag in [
            "  Artist: Fixture Band\n",
            "  Album: Fixture Album\n",
            &format!("  Title: {title}\n"),
            "  Track: 3\n",
            "  Date: 2024\n",
            "  Genre: Ambient\n",
        ] {
            assert!(out.contains(tag), "{name} lacks {tag:?}: {out}");
        }
        assert!(!out.contains("AO:"), "{name}: {out}");
    }
}

#[test]
fn flac_with_art_and_non_ascii_tags() {
    let out = info_of("with-art.flac");
    assert_eq!(
        out,
        "♪  Sigur Rós - Café ☕ 東京\n\
         ● Image  'Cover (front)' (png 8x8)\n\
         ● Audio  (flac 1ch 8000 Hz 3 kbps)\n\
         ● Duration  00:00:01\n\
         File tags:\n  \
           Artist: Sigur Rós\n  \
           Album: Fixture Album\n  \
           Title: Café ☕ 東京\n  \
           Track: 3\n  \
           Date: 2024\n  \
           Genre: Ambient\n"
    );
    // The mp3's APIC frame is described, never drawn.
    let out = info_of("with-art.mp3");
    assert!(
        out.contains("● Image  'Cover (front)' (png 8x8)\n"),
        "{out}"
    );
    assert!(!out.contains("PNG") && !out.contains('\x1b'), "{out}");
}

#[test]
fn untagged_file_still_gets_name_format_and_duration() {
    assert_eq!(
        info_of("untagged.wav"),
        "♪  untagged\n● Audio  (pcm 1ch 8000 Hz 64 kbps)\n● Duration  00:00:01\n"
    );
}

#[test]
fn crafted_tag_cannot_reach_the_terminal() {
    let out = info_of("crafted.flac");
    for injected in ["pwned", "\x1b]", "\x1b[2J", "\x07", "Song\nSecond"] {
        assert!(!out.contains(injected), "{injected:?} got through: {out:?}");
    }
    assert!(out.contains("Evil Song Second line"), "{out:?}");
}

#[test]
fn piped_output_is_plain_text() {
    let inputs: Vec<String> = ["with-art.flac", "with-art.mp3", "crafted.flac"]
        .map(fixture)
        .to_vec();
    let (out, _, _) = info(&inputs);
    assert!(!out.contains('\x1b') && !out.contains('\r'), "{out:?}");
}

#[test]
fn several_inputs_and_failures() {
    let dir = std::env::temp_dir().join(format!("plim_info_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let garbage = dir.join("not-audio.mp3");
    std::fs::write(&garbage, b"this is not audio").unwrap();
    let missing = dir.join("missing.flac");
    let empty = dir.join("empty");
    std::fs::create_dir(&empty).unwrap();

    let inputs = [
        fixture("untagged.wav"),
        garbage.to_string_lossy().into_owned(),
        missing.to_string_lossy().into_owned(),
        empty.to_string_lossy().into_owned(),
        fixture("tagged.m4a"),
    ];
    let (out, err, ok) = info(&inputs);
    let _ = std::fs::remove_dir_all(&dir);

    assert!(!ok);
    // Both good files, one blank line between them.
    assert!(out.starts_with("♪  untagged\n"), "{out}");
    assert!(
        out.contains("00:00:01\n\n♪  Fixture Band - M4A Song\n"),
        "{out}"
    );
    assert!(!out.contains("\n\n\n"), "{out}");
    // One stderr line per failing input, naming it.
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 3, "{err}");
    assert!(
        lines[0].starts_with("plim: '") && lines[0].contains("not-audio.mp3"),
        "{err}"
    );
    assert!(lines[1].contains("missing.flac"), "{err}");
    assert!(
        lines[2].contains("empty': no supported audio files found"),
        "{err}"
    );

    // A directory expands as it does for playback: every audio file in it, natural order.
    let (out, err, ok) = info(&[fixture("")]);
    assert!(ok && err.is_empty(), "{err}");
    let titles: Vec<&str> = out.lines().filter(|l| l.starts_with('♪')).collect();
    assert_eq!(titles.len(), 13, "{out}");
    assert!(titles[0].contains("Evil Song"), "{out}");
}
