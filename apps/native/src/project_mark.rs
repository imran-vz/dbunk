//! Project switcher marks: the stored choice as the shell draws it, and the
//! conversion of a user-picked picture into the small PNG that is stored.
//! Decoding is bounded, so a huge or hostile file fails instead of
//! exhausting memory.
use dbunk_lib::backend::project_marks::{
    MAX_PROJECT_IMAGE_BYTES, ProjectColor, ProjectMark, ProjectMarks,
};
use image::{ImageFormat, ImageReader, Limits, imageops::FilterType};
use std::{collections::BTreeMap, io::Cursor, path::Path, sync::Arc};

/// Largest picture file the picker accepts.
pub const SOURCE_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Largest picture side the decoder accepts.
const SOURCE_MAX_SIDE: u32 = 8192;
/// Decoder allocation budget.
const SOURCE_MAX_ALLOC: u64 = 256 * 1024 * 1024;
/// Stored size: 4x the 14 pt tile, sharp on Retina displays.
pub const ICON_PIXELS: u32 = 64;

/// How the switcher draws one project's mark.
#[derive(Clone, Debug)]
pub enum ShellMark {
    Color(ProjectColor),
    Image(Arc<gpui::Image>),
}

impl ShellMark {
    pub fn color(&self) -> Option<ProjectColor> {
        match self {
            Self::Color(color) => Some(*color),
            Self::Image(_) => None,
        }
    }
}

/// Builds the render state once per change, so frames never hash image bytes.
pub fn shell_marks(marks: ProjectMarks) -> BTreeMap<String, ShellMark> {
    marks
        .into_iter()
        .map(|(project, mark)| {
            let mark = match mark {
                ProjectMark::Color { color } => ShellMark::Color(color),
                ProjectMark::Image { png } => ShellMark::Image(Arc::new(gpui::Image::from_bytes(
                    gpui::ImageFormat::Png,
                    png,
                ))),
            };
            (project, mark)
        })
        .collect()
}

/// The tile letter: the project's first character, upper-cased.
pub fn initial(project: &str) -> String {
    use unicode_segmentation::UnicodeSegmentation as _;
    project
        .trim()
        .graphemes(true)
        .next()
        .map(str::to_uppercase)
        .unwrap_or_else(|| "?".into())
}

/// Reads a picked file and returns the stored PNG. Blocking: run it off the
/// UI thread.
pub fn read_icon(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::metadata(path).map_err(|_| "Could not read the image".to_owned())?;
    if !metadata.is_file() {
        return Err("Choose an image file".into());
    }
    if metadata.len() > SOURCE_MAX_BYTES {
        return Err("Choose an image smaller than 16 MB".into());
    }
    let bytes = std::fs::read(path).map_err(|_| "Could not read the image".to_owned())?;
    icon_png(&bytes)
}

/// Decodes a PNG, JPEG, WebP or GIF (first frame), crops it to a centred
/// square and scales it to `ICON_PIXELS`.
pub fn icon_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() as u64 > SOURCE_MAX_BYTES {
        return Err("Choose an image smaller than 16 MB".into());
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "Could not read the image".to_owned())?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif)
    ) {
        return Err("Choose a PNG, JPEG, WebP or GIF image".into());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(SOURCE_MAX_SIDE);
    limits.max_image_height = Some(SOURCE_MAX_SIDE);
    limits.max_alloc = Some(SOURCE_MAX_ALLOC);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|_| "Could not decode the image".to_owned())?;
    let icon = decoded.resize_to_fill(ICON_PIXELS, ICON_PIXELS, FilterType::Lanczos3);
    let icon = image::DynamicImage::ImageRgba8(icon.into_rgba8());
    let mut png = Vec::new();
    icon.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|_| "Could not convert the image".to_owned())?;
    if png.len() > MAX_PROJECT_IMAGE_BYTES {
        return Err("The image is too detailed to use as an icon".into());
    }
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let image = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let mut bytes = Vec::new();
        let image = match format {
            ImageFormat::Jpeg => {
                image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(image).into_rgb8())
            }
            _ => image::DynamicImage::ImageRgba8(image),
        };
        image
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    fn dimensions(png: &[u8]) -> (u32, u32) {
        let image = image::load_from_memory_with_format(png, ImageFormat::Png).unwrap();
        (image.width(), image.height())
    }

    #[test]
    fn pictures_become_small_square_pngs() {
        for (width, height, format) in [
            (640, 200, ImageFormat::Png),
            (90, 300, ImageFormat::Jpeg),
            (12, 12, ImageFormat::Gif),
        ] {
            let png = icon_png(&encoded(width, height, format)).unwrap();
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(png.len() <= MAX_PROJECT_IMAGE_BYTES);
            assert_eq!(dimensions(&png), (ICON_PIXELS, ICON_PIXELS));
        }
    }

    #[test]
    fn unsupported_or_broken_files_are_refused() {
        assert_eq!(
            icon_png(b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            Err("Choose a PNG, JPEG, WebP or GIF image".into())
        );
        let mut truncated = encoded(64, 64, ImageFormat::Png);
        truncated.truncate(40);
        assert_eq!(
            icon_png(&truncated),
            Err("Could not decode the image".into())
        );
        assert_eq!(
            icon_png(b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0"),
            Err("Choose a PNG, JPEG, WebP or GIF image".into())
        );
    }

    #[test]
    fn oversized_dimensions_fail_before_decoding() {
        // A valid header claiming 9000 x 1 pixels: the limit refuses it.
        let png = encoded(SOURCE_MAX_SIDE + 1, 1, ImageFormat::Png);
        assert_eq!(icon_png(&png), Err("Could not decode the image".into()));
    }

    #[test]
    fn initials_use_the_first_character() {
        assert_eq!(initial("acme"), "A");
        assert_eq!(initial("  billing"), "B");
        assert_eq!(initial("ëvents"), "Ë");
        assert_eq!(initial("東京"), "東");
        assert_eq!(initial(""), "?");
    }

    #[test]
    fn shell_marks_keep_every_project() {
        let mut marks = ProjectMarks::new();
        marks.insert(
            "Acme".into(),
            ProjectMark::Color {
                color: ProjectColor::Blue,
            },
        );
        marks.insert(
            "Billing".into(),
            ProjectMark::Image {
                png: encoded(4, 4, ImageFormat::Png),
            },
        );
        let shell = shell_marks(marks);
        assert_eq!(shell["Acme"].color(), Some(ProjectColor::Blue));
        assert!(matches!(shell["Billing"], ShellMark::Image(_)));
    }
}
