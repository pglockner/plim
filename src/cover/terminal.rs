use std::io::{self, Cursor, IsTerminal, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::ImageFormat;
use image::imageops::FilterType;

use crate::cover::CoverArt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalGraphics {
    Kitty,
    ITerm2,
    Sixel,
    None,
}

/// Detect whether the current terminal supports Kitty, iTerm2, or Sixel inline graphics.
pub fn detect_protocol() -> TerminalGraphics {
    if !io::stdout().is_terminal() {
        return TerminalGraphics::None;
    }

    let term = std::env::var("TERM").unwrap_or_default().to_ascii_lowercase();
    if term == "dumb" {
        return TerminalGraphics::None;
    }
    let term_program = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let lc_terminal = std::env::var("LC_TERMINAL")
        .unwrap_or_default()
        .to_ascii_lowercase();

    // Kitty Graphics Protocol (Kitty, Ghostty, Konsole >= 22.04)
    if std::env::var_os("KITTY_WINDOW_ID").is_some()
        || term.contains("kitty")
        || term.contains("ghostty")
        || term_program.contains("ghostty")
        || term_program.contains("kitty")
        || is_modern_konsole()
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

fn is_modern_konsole() -> bool {
    std::env::var("KONSOLE_VERSION")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .map(|ver| ver >= 220400)
        .unwrap_or(false)
}

/// Render inline cover art to stdout if the terminal supports a graphics protocol.
/// Returns `true` if the image was rendered, or `false` on unsupported terminals / background runs.
pub fn render_inline(cover: &CoverArt) -> bool {
    if !crate::ui::is_foreground_tty() {
        return false;
    }
    match detect_protocol() {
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
    const BAYER4: [[i16; 4]; 4] = [
        [0, 8, 2, 10],
        [12, 4, 14, 6],
        [3, 11, 1, 9],
        [15, 7, 13, 5],
    ];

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
}
