pub mod terminal;

#[cfg(feature = "cover-window")]
pub mod window;

use std::path::Path;

use image::{DynamicImage, ImageFormat};

use crate::decoder::EmbeddedCover;

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];
const COVER_STEMS: &[&str] = &["cover", "folder", "front", "album"];

#[derive(Clone)]
pub struct CoverArt {
    pub label: String,
    pub format_name: String,
    pub width: u32,
    pub height: u32,
    pub image: DynamicImage,
}

impl std::fmt::Debug for CoverArt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoverArt")
            .field("label", &self.label)
            .field("format_name", &self.format_name)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

/// Load cover art from embedded Symphonia `Visual` metadata, falling back to `cover.*`/`folder.*`/`front.*`/`album.*`
/// in the track's directory.
pub fn load_cover_art(track_path: &Path, embedded: Option<&EmbeddedCover>) -> Option<CoverArt> {
    if let Some(emb) = embedded
        && let Some(art) = decode_cover_bytes(&emb.data, emb.label.clone(), Some(&emb.format_hint))
    {
        return Some(art);
    }

    find_directory_cover(track_path)
}

/// An embedded cover's width and height, read from its header without decoding the image.
pub fn embedded_dimensions(embedded: &EmbeddedCover) -> Option<(u32, u32)> {
    image::ImageReader::new(std::io::Cursor::new(&embedded.data))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

fn decode_cover_bytes(data: &[u8], label: String, format_hint: Option<&str>) -> Option<CoverArt> {
    let guessed_fmt = image::guess_format(data).ok();
    let image = image::load_from_memory(data).ok()?;
    let width = image.width();
    let height = image.height();

    let format_name = guessed_fmt
        .map(format_short_name)
        .or_else(|| format_hint.map(str::to_string))
        .unwrap_or_else(|| "image".to_string());

    Some(CoverArt {
        label,
        format_name,
        width,
        height,
        image,
    })
}

fn find_directory_cover(track_path: &Path) -> Option<CoverArt> {
    let dir = track_path.parent()?;
    let entries = std::fs::read_dir(dir).ok()?;

    // Collect candidate files with priority matching COVER_STEMS order (cover.* before folder.*).
    let mut best: Option<(usize, std::path::PathBuf)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };

        let ext_lower = ext.to_ascii_lowercase();
        if !IMAGE_EXTS.contains(&ext_lower.as_str()) {
            continue;
        }

        let stem_lower = stem.to_ascii_lowercase();
        if let Some(priority) = COVER_STEMS.iter().position(|&s| s == stem_lower) {
            let replace = match &best {
                None => true,
                Some((best_prio, _)) => priority < *best_prio,
            };
            if replace {
                best = Some((priority, path));
            }
        }
    }

    let (_, cover_path) = best?;
    let bytes = std::fs::read(&cover_path).ok()?;
    let label = cover_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Cover (front)")
        .to_string();

    decode_cover_bytes(&bytes, label, None)
}

fn format_short_name(fmt: ImageFormat) -> String {
    match fmt {
        ImageFormat::Jpeg => "jpeg".to_string(),
        ImageFormat::Png => "png".to_string(),
        ImageFormat::WebP => "webp".to_string(),
        ImageFormat::Gif => "gif".to_string(),
        ImageFormat::Bmp => "bmp".to_string(),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_directory_cover_fallback() {
        let dir = std::env::temp_dir().join(format!("plim_cover_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let track_path = dir.join("01 - Track.flac");
        std::fs::write(&track_path, b"").unwrap();

        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([64, 128, 192]));
        img.save(dir.join("cover.png")).unwrap();

        let art = load_cover_art(&track_path, None).expect("expected cover.png fallback");
        assert_eq!(art.format_name, "png");
        assert_eq!(art.width, 16);
        assert_eq!(art.height, 16);
        assert_eq!(art.label, "cover.png");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
