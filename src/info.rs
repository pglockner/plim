//! `plim --info`: print what plim knows about each input, then exit.
//!
//! Reads only the container headers and tags: no audio device, raw mode, key reading, window
//! title, control socket, or cover drawing.

use std::io::{self, Write};

use crate::cli;
use crate::decoder::TrackDecoder;
use crate::ui::sanitize;
use crate::view::{self, Term};

/// Print every file the inputs expand to, one blank line between files. A failing input gets
/// one line on `err` and the rest are still printed. Returns whether every input was read.
pub fn run(
    inputs: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
    term: Term,
) -> io::Result<bool> {
    let mut all_read = true;
    let mut first = true;
    for raw in inputs {
        let found = match cli::resolve_inputs(std::slice::from_ref(raw)) {
            Ok(found) => found,
            Err(e) => {
                warn(err, &format!("plim: '{raw}': {e}"))?;
                all_read = false;
                continue;
            }
        };
        for note in found.skip_notices() {
            warn(err, &note)?;
        }
        for path in &found.tracks {
            match TrackDecoder::open(path) {
                Ok(decoder) => {
                    if !first {
                        out.write_all(b"\n")?;
                    }
                    first = false;
                    out.write_all(view::info(path, &decoder.info, term).as_bytes())?;
                }
                Err(e) => {
                    warn(err, &format!("plim: '{}': {e}", path.display()))?;
                    all_read = false;
                }
            }
        }
    }
    out.flush()?;
    Ok(all_read)
}

fn warn(err: &mut impl Write, text: &str) -> io::Result<()> {
    writeln!(err, "{}", sanitize(text))
}
