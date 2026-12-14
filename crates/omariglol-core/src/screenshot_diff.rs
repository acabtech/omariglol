//! Screenshot diffing for regression runs.
//!
//! A screenshot capture is only useful as a test if two runs can be compared.
//! [`diff_images`] decodes both images (PNG, BMP or JPEG), compares them pixel
//! by pixel with an optional per-channel threshold, and reports what changed:
//! the count, the fraction, the largest delta and the bounding box of the
//! changed area. [`ImageDiff::to_png`] renders the same comparison as an image
//! where changed pixels are red, for a human to look at.
//!
//! Images of different sizes are rejected rather than compared over their
//! overlap: a resized screen is a real regression, and silently ignoring the
//! extra area would hide it.

use image::RgbaImage;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::screenshot::Screenshot;

/// The default threshold: any per-channel difference counts.
pub const DEFAULT_THRESHOLD: u8 = 0;

/// The bounding box of the pixels that changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedRegion {
    /// Left edge, in pixels.
    pub x: u32,
    /// Top edge, in pixels.
    pub y: u32,
    /// Width, in pixels.
    pub width: u32,
    /// Height, in pixels.
    pub height: u32,
}

/// The result of comparing two screenshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageDiff {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Pixels whose largest channel delta exceeded the threshold.
    pub changed_pixels: u64,
    /// Pixels compared (`width * height`).
    pub total_pixels: u64,
    /// The largest per-channel delta seen anywhere.
    pub max_delta: u8,
    /// The bounding box of changed pixels, if any.
    pub changed_region: Option<ChangedRegion>,
    /// `changed_pixels / total_pixels`, in `0..=1`.
    pub changed_fraction: f64,
    /// RGBA pixels of the rendered diff (the after image, changed pixels red).
    #[serde(skip)]
    pub diff: Vec<u8>,
}

impl ImageDiff {
    /// True when nothing changed.
    pub fn is_identical(&self) -> bool {
        self.changed_pixels == 0
    }

    /// Encode the rendered diff as PNG.
    pub fn to_png(&self) -> Result<Vec<u8>> {
        let image = RgbaImage::from_raw(self.width, self.height, self.diff.clone())
            .ok_or_else(|| Error::Malformed("diff buffer does not match its dimensions".into()))?;
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|err| Error::Malformed(format!("cannot encode diff image: {err}")))?;
        Ok(png)
    }
}

fn decode(data: &[u8]) -> Result<RgbaImage> {
    image::load_from_memory(data)
        .map(|image| image.to_rgba8())
        .map_err(|err| Error::Malformed(format!("cannot decode screenshot image: {err}")))
}

/// Compare two encoded screenshots.
///
/// `threshold` is the largest per-channel delta still considered equal, so
/// `0` flags any difference and higher values tolerate compression or
/// rendering noise.
pub fn diff_images(before: &[u8], after: &[u8], threshold: u8) -> Result<ImageDiff> {
    let before = decode(before)?;
    let after = decode(after)?;
    if before.dimensions() != after.dimensions() {
        let (bw, bh) = before.dimensions();
        let (aw, ah) = after.dimensions();
        return Err(Error::Malformed(format!(
            "screenshot sizes differ: {bw}x{bh} before, {aw}x{ah} after"
        )));
    }

    let (width, height) = after.dimensions();
    let mut diff = after.clone().into_raw();
    let mut changed_pixels = 0u64;
    let mut max_delta = 0u8;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (width, height, 0u32, 0u32);

    for y in 0..height {
        for x in 0..width {
            let before_pixel = before.get_pixel(x, y);
            let after_pixel = after.get_pixel(x, y);
            let delta = before_pixel
                .0
                .iter()
                .zip(after_pixel.0)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            max_delta = max_delta.max(delta);
            if delta > threshold {
                changed_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                let index = ((y * width + x) * 4) as usize;
                diff[index..index + 4].copy_from_slice(&[0xFF, 0x00, 0x00, 0xFF]);
            }
        }
    }

    let total_pixels = u64::from(width) * u64::from(height);
    Ok(ImageDiff {
        width,
        height,
        changed_pixels,
        total_pixels,
        max_delta,
        changed_region: (changed_pixels > 0).then(|| ChangedRegion {
            x: min_x,
            y: min_y,
            width: max_x - min_x + 1,
            height: max_y - min_y + 1,
        }),
        changed_fraction: if total_pixels == 0 {
            0.0
        } else {
            changed_pixels as f64 / total_pixels as f64
        },
        diff,
    })
}

/// Compare two captured [`Screenshot`]s.
pub fn diff_screenshots(
    before: &Screenshot,
    after: &Screenshot,
    threshold: u8,
) -> Result<ImageDiff> {
    diff_images(&before.data, &after.data, threshold)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encode RGBA pixels as PNG, the format the diff tests feed in.
    fn png(width: u32, height: u32, pixels: &[[u8; 4]]) -> Vec<u8> {
        assert_eq!(pixels.len(), (width * height) as usize);
        let image = RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba(pixels[(y * width + x) as usize])
        });
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn flat(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        png(width, height, &vec![color; (width * height) as usize])
    }

    #[test]
    fn test_identical_images() {
        let image = flat(4, 2, [10, 20, 30, 255]);
        let diff = diff_images(&image, &image, 0).unwrap();
        assert!(diff.is_identical());
        assert_eq!(diff.changed_pixels, 0);
        assert_eq!(diff.total_pixels, 8);
        assert_eq!(diff.max_delta, 0);
        assert_eq!(diff.changed_region, None);
        assert_eq!(diff.changed_fraction, 0.0);
        assert_eq!(diff.diff.len(), 8 * 4);
    }

    #[test]
    fn test_one_changed_pixel_region_and_render() {
        let before = flat(4, 2, [0, 0, 0, 255]);
        let mut pixels = vec![[0, 0, 0, 255]; 8];
        pixels[5] = [10, 20, 30, 255]; // x = 1, y = 1
        let after = png(4, 2, &pixels);

        let diff = diff_images(&before, &after, 0).unwrap();
        assert_eq!(diff.changed_pixels, 1);
        assert_eq!(diff.max_delta, 30);
        assert_eq!(
            diff.changed_region,
            Some(ChangedRegion {
                x: 1,
                y: 1,
                width: 1,
                height: 1
            })
        );
        assert!((diff.changed_fraction - 0.125).abs() < 1e-12);
        // The changed pixel is red, the others keep the after image.
        // Pixel (x = 1, y = 1) in a 4-wide image: byte offset (1 * 4 + 1) * 4.
        let index = 5 * 4usize;
        assert_eq!(&diff.diff[index..index + 4], &[0xFF, 0x00, 0x00, 0xFF]);
        assert_eq!(&diff.diff[0..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn test_threshold_tolerates_small_deltas() {
        let before = flat(1, 1, [100, 100, 100, 255]);
        let after = flat(1, 1, [110, 100, 100, 255]); // delta 10
        assert_eq!(diff_images(&before, &after, 9).unwrap().changed_pixels, 1);
        assert_eq!(diff_images(&before, &after, 10).unwrap().changed_pixels, 0);
        // max_delta still reports the difference that was tolerated.
        assert_eq!(diff_images(&before, &after, 10).unwrap().max_delta, 10);
    }

    #[test]
    fn test_alpha_counts_as_a_change() {
        let before = flat(1, 1, [0, 0, 0, 0]);
        let after = flat(1, 1, [0, 0, 0, 255]);
        assert_eq!(diff_images(&before, &after, 0).unwrap().changed_pixels, 1);
    }

    #[test]
    fn test_size_mismatch_is_an_error() {
        let error = diff_images(&flat(2, 2, [0, 0, 0, 255]), &flat(3, 2, [0, 0, 0, 255]), 0)
            .unwrap_err()
            .to_string();
        assert!(error.contains("sizes differ"), "{error}");
        assert!(error.contains("2x2"), "{error}");
        assert!(error.contains("3x2"), "{error}");
    }

    #[test]
    fn test_undecodable_image_is_an_error() {
        let error = diff_images(b"not an image", b"not an image", 0)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot decode"), "{error}");
    }

    #[test]
    fn test_diff_renders_back_to_a_valid_png() {
        let before = flat(3, 2, [0, 0, 0, 255]);
        let after = flat(3, 2, [0, 0, 0, 255]);
        let diff = diff_images(&before, &after, 0).unwrap();
        let rendered = diff.to_png().unwrap();
        assert_eq!(
            crate::screenshot::ImageFormat::sniff(&rendered),
            crate::screenshot::ImageFormat::Png
        );
        let decoded = decode(&rendered).unwrap();
        assert_eq!(decoded.dimensions(), (3, 2));
    }
}
