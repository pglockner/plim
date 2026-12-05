use std::io::{self, Cursor, Write};
#[cfg(unix)]
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::ImageFormat;
use image::imageops::FilterType;

use crate::cli::GraphicsMode;
use crate::cover::CoverArt;

/// Save the cursor (DECSC), then a Kitty graphics query (`a=q` on a 1x1 RGB pixel) followed by
/// Primary Device Attributes (DA1).
///
/// Sending DA1 second lets the probe stop as soon as the DA1 reply arrives — every terminal
/// handles input in order, so any Kitty `OK` reply has already arrived before DA1 and no trailing
/// probe bytes remain in stdin.
#[cfg(unix)]
const PROBE_SEQ: &[u8] = b"\x1b7\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c";

/// Restore the cursor saved by `PROBE_SEQ` (DECRC) and erase to the end of the line. Terminals
/// that don't parse the query (Terminal.app, for one) print its text; this wipes it.
#[cfg(unix)]
const PROBE_WIPE: &[u8] = b"\x1b8\x1b[K";

/// Probing is opt-in, so the user has accepted a short delay. A longer wait also catches replies
/// over slow links (ssh) that would otherwise arrive after the input thread starts and be read
/// as keys.
#[cfg(unix)]
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// In a narrower terminal, printed query text could wrap and scroll the screen, and restoring the
/// cursor would no longer wipe it.
#[cfg(unix)]
const PROBE_MIN_COLUMNS: u16 = 40;

#[cfg(unix)]
const PROBE_MAX_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalGraphics {
    Kitty,
    ITerm2,
    Sixel,
    None,
}

/// Choose the inline image protocol for this run.
///
/// Stdout that is not an ANSI terminal (piped, or `TERM=dumb`) gets `None` whatever the mode, so
/// no image or query escape is ever written there. `auto` recognizes terminals from environment
/// variables; `probe` also asks the terminal when the environment names none, but only when
/// `may_probe` (plim is the foreground job) and before any thread reads stdin. An explicit
/// protocol skips detection.
pub fn choose_protocol(mode: GraphicsMode, may_probe: bool) -> TerminalGraphics {
    resolve(
        mode,
        crate::ui::stdout_supports_ansi(),
        detect_from_current_env,
        || {
            if may_probe {
                probe_terminal()
            } else {
                TerminalGraphics::None
            }
        },
    )
}

fn resolve(
    mode: GraphicsMode,
    ansi_stdout: bool,
    from_env: impl FnOnce() -> TerminalGraphics,
    probe: impl FnOnce() -> TerminalGraphics,
) -> TerminalGraphics {
    if !ansi_stdout {
        return TerminalGraphics::None;
    }
    match mode {
        GraphicsMode::Kitty => TerminalGraphics::Kitty,
        GraphicsMode::Iterm2 => TerminalGraphics::ITerm2,
        GraphicsMode::Sixel => TerminalGraphics::Sixel,
        GraphicsMode::Auto => from_env(),
        GraphicsMode::Probe => match from_env() {
            TerminalGraphics::None => probe(),
            known => known,
        },
    }
}

fn detect_from_current_env() -> TerminalGraphics {
    let term = std::env::var("TERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let term_program = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let lc_terminal = std::env::var("LC_TERMINAL")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let has_kitty_window_id = std::env::var_os("KITTY_WINDOW_ID").is_some();
    let konsole_version = std::env::var("KONSOLE_VERSION")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());

    detect_from_env(
        &term,
        &term_program,
        &lc_terminal,
        has_kitty_window_id,
        konsole_version,
    )
}

fn detect_from_env(
    term: &str,
    term_program: &str,
    lc_terminal: &str,
    has_kitty_window_id: bool,
    konsole_version: Option<u32>,
) -> TerminalGraphics {
    // Kitty Graphics Protocol (Kitty, Ghostty, Rex, Konsole >= 22.04)
    if has_kitty_window_id
        || term.contains("kitty")
        || term.contains("ghostty")
        || term_program.contains("ghostty")
        || term_program.contains("kitty")
        || term_program == "rex"
        || konsole_version.is_some_and(|ver| ver >= 220400)
    {
        return TerminalGraphics::Kitty;
    }

    // iTerm2 Inline Images Protocol (iTerm2, WezTerm, Mintty, Tabby, Rio)
    if term_program.contains("iterm")
        || lc_terminal.contains("iterm")
        || term_program.contains("wezterm")
        || term_program.contains("mintty")
        || term_program.contains("tabby")
        || term_program.contains("rio")
    {
        return TerminalGraphics::ITerm2;
    }

    // Sixel (foot, mlterm, contour, yaft, explicit sixel TERM)
    if term.contains("sixel")
        || term.starts_with("foot")
        || term.starts_with("mlterm")
        || term.starts_with("yaft")
        || term_program.contains("contour")
        || term_program.contains("blackbox")
    {
        return TerminalGraphics::Sixel;
    }

    TerminalGraphics::None
}

#[cfg(unix)]
fn probe_terminal() -> TerminalGraphics {
    // `is_foreground_tty` also requires stdin to be a terminal.
    if !crate::ui::is_foreground_tty()
        || !crossterm::terminal::is_raw_mode_enabled().unwrap_or(false)
        || !stdout_columns().is_some_and(|cols| cols >= PROBE_MIN_COLUMNS)
    {
        return TerminalGraphics::None;
    }

    {
        let mut out = io::stdout().lock();
        if out.write_all(PROBE_SEQ).is_err() || out.flush().is_err() {
            return TerminalGraphics::None;
        }
    }
    let reply = read_probe_reply();
    {
        let mut out = io::stdout().lock();
        let _ = out.write_all(PROBE_WIPE);
        let _ = out.flush();
    }
    parse_probe_response(&reply)
}

/// Width of the terminal on stdout. Asks stdout directly: `crossterm::terminal::size` opens
/// `/dev/tty`, which makes an exiting session leader wait for its terminal's output to drain.
#[cfg(unix)]
fn stdout_columns() -> Option<u16> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes one `winsize` into `size`, which outlives the call.
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
    (rc == 0).then_some(size.ws_col)
}

/// Read the terminal's reply until the DA1 answer, `PROBE_MAX_BYTES`, or `PROBE_TIMEOUT`.
#[cfg(unix)]
fn read_probe_reply() -> Vec<u8> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut buf = Vec::with_capacity(64);
    let mut chunk = [0u8; 256];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }

        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: `pfd` points to a single valid `pollfd` for the duration of the call.
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 || (pfd.revents & libc::POLLIN) == 0 {
            break;
        }

        // SAFETY: `chunk` is a valid mutable buffer of `chunk.len()` bytes.
        let n = unsafe {
            libc::read(
                libc::STDIN_FILENO,
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                chunk.len(),
            )
        };
        if n <= 0 {
            break;
        }

        buf.extend_from_slice(&chunk[..n as usize]);
        if parse_da1_attrs(&buf).is_some() || buf.len() >= PROBE_MAX_BYTES {
            break;
        }
    }
    buf
}

#[cfg(not(unix))]
fn probe_terminal() -> TerminalGraphics {
    TerminalGraphics::None
}

#[cfg_attr(not(unix), allow(dead_code))]
fn parse_probe_response(buf: &[u8]) -> TerminalGraphics {
    if has_kitty_ok(buf) {
        return TerminalGraphics::Kitty;
    }
    if let Some(attrs) = parse_da1_attrs(buf)
        && attrs.split(|&b| b == b';').any(|attr| attr == b"4")
    {
        return TerminalGraphics::Sixel;
    }
    TerminalGraphics::None
}

#[cfg_attr(not(unix), allow(dead_code))]
fn has_kitty_ok(buf: &[u8]) -> bool {
    const PREFIX: &[u8] = b"\x1b_Gi=31;OK";
    buf.windows(PREFIX.len() + 1)
        .any(|w| w.starts_with(PREFIX) && matches!(w[PREFIX.len()], b'\x1b' | b'\x07' | 0x9c))
}

#[cfg_attr(not(unix), allow(dead_code))]
fn parse_da1_attrs(buf: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while i + 3 <= buf.len() {
        if &buf[i..i + 3] == b"\x1b[?" {
            let start = i + 3;
            let mut j = start;
            while j < buf.len() && (buf[j].is_ascii_digit() || buf[j] == b';') {
                j += 1;
            }
            if j < buf.len() && buf[j] == b'c' {
                return Some(&buf[start..j]);
            }
        }
        i += 1;
    }
    None
}

/// Render inline cover art to stdout using the detected terminal graphics protocol.
/// Returns `true` if the image was rendered, or `false` on unsupported terminals / background runs.
pub fn render_inline(cover: &CoverArt, protocol: TerminalGraphics) -> bool {
    if !crate::ui::is_foreground_tty() {
        return false;
    }
    match protocol {
        TerminalGraphics::Kitty => {
            render_kitty(cover);
            true
        }
        TerminalGraphics::ITerm2 => {
            render_iterm2(cover);
            true
        }
        TerminalGraphics::Sixel => {
            render_sixel(cover);
            true
        }
        TerminalGraphics::None => false,
    }
}

fn encode_resized_png(cover: &CoverArt, max_px: u32) -> Option<Vec<u8>> {
    let resized = cover.image.resize(max_px, max_px, FilterType::Triangle);
    let mut png_bytes = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .ok()?;
    Some(png_bytes)
}

fn render_kitty(cover: &CoverArt) {
    let Some(png_bytes) = encode_resized_png(cover, 240) else {
        return;
    };
    let encoded = BASE64.encode(png_bytes);
    let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(4096).collect();
    if chunks.is_empty() {
        return;
    }

    let mut out = io::stdout().lock();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        let more = if is_last { 0 } else { 1 };
        if idx == 0 {
            // a=T transmit+display, f=100 PNG, r=10 rows tall (aspect ratio preserved), q=2 quiet
            let _ = write!(out, "\x1b_Ga=T,f=100,r=10,q=2,m={more};");
        } else {
            let _ = write!(out, "\x1b_Gm={more};");
        }
        let _ = out.write_all(chunk);
        let _ = out.write_all(b"\x1b\\");
    }
    let _ = out.write_all(b"\r\n");
    let _ = out.flush();
}

fn render_iterm2(cover: &CoverArt) {
    let Some(png_bytes) = encode_resized_png(cover, 240) else {
        return;
    };
    let encoded = BASE64.encode(&png_bytes);
    let mut out = io::stdout().lock();
    let _ = write!(
        out,
        "\x1b]1337;File=inline=1;size={};height=10;preserveAspectRatio=1:{encoded}\x07\r\n",
        png_bytes.len()
    );
    let _ = out.flush();
}

/// Pure-Rust Sixel encoder with 6x6x6 RGB palette + 4x4 Bayer ordered dithering and RLE output.
fn render_sixel(cover: &CoverArt) {
    let resized = cover.image.resize(180, 180, FilterType::Triangle).to_rgb8();
    let sixel = encode_sixel_rgb(&resized);
    let mut out = io::stdout().lock();
    let _ = out.write_all(sixel.as_bytes());
    let _ = out.write_all(b"\r\n");
    let _ = out.flush();
}

fn encode_sixel_rgb(img: &image::RgbImage) -> String {
    const BAYER4: [[i16; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

    let w = img.width() as usize;
    let h = img.height() as usize;
    if w == 0 || h == 0 {
        return String::new();
    }

    // Quantize every pixel into a 6x6x6 color cube (216 indices) with subtle ordered dithering.
    let mut indexed = vec![0u8; w * h];
    let mut used = [false; 216];

    for y in 0..h {
        for x in 0..w {
            let px = img.get_pixel(x as u32, y as u32);
            let dither = (BAYER4[y & 3][x & 3] - 8) * 3;
            let qr = quantize_level(px[0], dither);
            let qg = quantize_level(px[1], dither);
            let qb = quantize_level(px[2], dither);
            let idx = (qr * 36 + qg * 6 + qb) as usize;
            indexed[y * w + x] = idx as u8;
            used[idx] = true;
        }
    }

    let mut out = String::with_capacity(w * h);
    // DCS P1;P2;P3 q -> P2=1 keeps background transparent for unset bits.
    out.push_str("\x1bP0;1q");
    // Raster attributes: aspect 1:1, width, height
    out.push_str(&format!("\"1;1;{w};{h}"));

    // Emit color registers only for palette entries actually used.
    for (idx, &is_used) in used.iter().enumerate() {
        if !is_used {
            continue;
        }
        let r = ((idx / 36) * 20) as u32;
        let g = (((idx / 6) % 6) * 20) as u32;
        let b = ((idx % 6) * 20) as u32;
        out.push_str(&format!("#{idx};2;{r};{g};{b}"));
    }

    let mut band_colors = [false; 216];
    let mut row_chars = vec![0u8; w];

    for band_y in (0..h).step_by(6) {
        band_colors.fill(false);
        let band_h = (h - band_y).min(6);

        for dy in 0..band_h {
            let row = &indexed[(band_y + dy) * w..(band_y + dy + 1) * w];
            for &c in row {
                band_colors[c as usize] = true;
            }
        }

        let mut first_in_band = true;
        for (color_idx, &present) in band_colors.iter().enumerate() {
            if !present {
                continue;
            }
            if !first_in_band {
                out.push('$'); // Graphics carriage return (overlay next color on same band)
            }
            first_in_band = false;

            out.push_str(&format!("#{color_idx}"));

            let c_u8 = color_idx as u8;
            for x in 0..w {
                let mut bits = 0u8;
                for dy in 0..band_h {
                    if indexed[(band_y + dy) * w + x] == c_u8 {
                        bits |= 1 << dy;
                    }
                }
                row_chars[x] = bits + 63;
            }

            // RLE encode the band line
            let mut x = 0;
            while x < w {
                let ch = row_chars[x];
                let mut run = 1usize;
                while x + run < w && row_chars[x + run] == ch {
                    run += 1;
                }
                if run >= 4 {
                    out.push_str(&format!("!{run}{}", ch as char));
                } else {
                    for _ in 0..run {
                        out.push(ch as char);
                    }
                }
                x += run;
            }
        }

        if band_y + 6 < h {
            out.push('-'); // Graphics newline (advance 6 pixels down)
        }
    }

    out.push_str("\x1b\\");
    out
}

#[inline]
fn quantize_level(channel: u8, dither: i16) -> u8 {
    let v = (i16::from(channel) + dither).clamp(0, 255) as u16;
    ((v * 5 + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixel_encoder_produces_valid_dcs_frame() {
        let mut img = image::RgbImage::new(12, 12);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 20) as u8, (y * 20) as u8, 128]);
        }
        let encoded = encode_sixel_rgb(&img);
        assert!(encoded.starts_with("\x1bP0;1q"));
        assert!(encoded.ends_with("\x1b\\"));
        assert!(encoded.contains("\"1;1;12;12"));
    }

    #[test]
    fn probe_response_detects_kitty_sixel_and_none() {
        // Rex / Ghostty / Kitty: Kitty OK followed by DA1
        assert_eq!(
            parse_probe_response(b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c"),
            TerminalGraphics::Kitty
        );
        // C1 ST (0x9c) terminator and leading noise
        assert_eq!(
            parse_probe_response(b"z\x1b_Gi=31;OK\x9c\x1b[?62;22c"),
            TerminalGraphics::Kitty
        );
        // Kitty preferred when terminal advertises both Kitty and Sixel
        assert_eq!(
            parse_probe_response(b"\x1b_Gi=31;OK\x1b\\\x1b[?62;4;22c"),
            TerminalGraphics::Kitty
        );
        // Sixel advertised via DA1 attribute 4
        assert_eq!(
            parse_probe_response(b"\x1b[?62;4;22c"),
            TerminalGraphics::Sixel
        );
        assert_eq!(
            parse_probe_response(b"\x1b[?64;1;2;4;6;9;15;21;22c"),
            TerminalGraphics::Sixel
        );
        // Attribute 4 must match as a full token, not a digit inside 64/14/24/40
        assert_eq!(
            parse_probe_response(b"\x1b[?64;14;24;40c"),
            TerminalGraphics::None
        );
        // Kitty error reply + plain DA1
        assert_eq!(
            parse_probe_response(b"\x1b_Gi=31;ENOTSUP:bad\x1b\\\x1b[?62;22c"),
            TerminalGraphics::None
        );
        // Plain VT terminal or timeout
        assert_eq!(parse_probe_response(b"\x1b[?1;2c"), TerminalGraphics::None);
        assert_eq!(parse_probe_response(b""), TerminalGraphics::None);
    }

    #[test]
    fn da1_parser_requires_complete_sequence() {
        assert_eq!(parse_da1_attrs(b"\x1b[?62;22"), None);
        assert_eq!(parse_da1_attrs(b"\x1b[?14;6u"), None);
        assert_eq!(
            parse_da1_attrs(b"\x1b_Gi=31;OK\x1b\\\x1b[?62;22c"),
            Some(b"62;22".as_slice())
        );
    }

    #[test]
    fn dumb_output_beats_every_mode_and_only_probe_mode_probes() {
        use GraphicsMode::*;
        use TerminalGraphics as G;
        use std::cell::Cell;

        let probed = Cell::new(false);
        let probe = || {
            probed.set(true);
            G::Kitty
        };
        let all = [Auto, Probe, Kitty, Iterm2, Sixel];

        // TERM=dumb or piped stdout: no protocol, even an explicit one, and no probe.
        for mode in all {
            assert_eq!(resolve(mode, false, || G::Kitty, probe), G::None);
        }
        assert!(!probed.get());

        // An explicit protocol overrides the environment.
        assert_eq!(resolve(Sixel, true, || G::Kitty, probe), G::Sixel);
        assert_eq!(resolve(Iterm2, true, || G::None, probe), G::ITerm2);
        // auto never probes; probe skips the probe when the environment names the terminal.
        assert_eq!(resolve(Auto, true, || G::None, probe), G::None);
        assert_eq!(resolve(Probe, true, || G::ITerm2, probe), G::ITerm2);
        assert!(!probed.get());

        assert_eq!(resolve(Probe, true, || G::None, probe), G::Kitty);
        assert!(probed.get());
    }

    #[test]
    fn env_detection_handles_known_and_unknown_terminals() {
        assert_eq!(
            detect_from_env("xterm-256color", "rex", "", false, None),
            TerminalGraphics::Kitty
        );
        assert_eq!(
            detect_from_env("xterm-256color", "ghostty", "", false, None),
            TerminalGraphics::Kitty
        );
        assert_eq!(
            detect_from_env("xterm-256color", "", "", false, Some(220400)),
            TerminalGraphics::Kitty
        );
        assert_eq!(
            detect_from_env("xterm-256color", "", "", false, Some(211200)),
            TerminalGraphics::None
        );
        assert_eq!(
            detect_from_env("xterm-256color", "iterm.app", "", false, None),
            TerminalGraphics::ITerm2
        );
        assert_eq!(
            detect_from_env("foot", "", "", false, None),
            TerminalGraphics::Sixel
        );
        assert_eq!(
            detect_from_env("xterm-256color", "unknown-term", "", false, None),
            TerminalGraphics::None
        );
    }
}
