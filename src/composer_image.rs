//! Bounded binary input shared by the server and the native composer.

use std::io::Cursor;

use anyhow::{Context, Result, ensure};
use image::{DynamicImage, ImageFormat, ImageReader, Limits};

pub const MAX_IMAGE_FILES: usize = 4;
pub const MAX_IMAGE_BYTES: usize = 1024 * 1024;
pub const MAX_IMAGE_TOTAL_BYTES: usize = 1536 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct ComposerImage {
    pub filename: String,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for ComposerImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComposerImage")
            .field("filename", &self.filename)
            .field("mime", &self.mime)
            .field("byte_count", &self.bytes.len())
            .finish()
    }
}

pub fn image_mime(bytes: &[u8]) -> Result<&'static str> {
    match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => Ok("image/png"),
        Ok(ImageFormat::Jpeg) => Ok("image/jpeg"),
        _ => anyhow::bail!("Only PNG and JPEG images are supported"),
    }
}

pub fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    ensure!(
        bytes.len() <= MAX_IMAGE_BYTES,
        "Each image may be at most 1 MiB"
    );
    let format = match image_mime(bytes)? {
        "image/png" => ImageFormat::Png,
        _ => ImageFormat::Jpeg,
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .context("Invalid or oversized image")?;
    let (width, height) = image::ImageDecoder::dimensions(&decoder);
    ensure!(
        u64::from(width) * u64::from(height) <= 12_000_000,
        "Image exceeds 12 megapixels"
    );
    DynamicImage::from_decoder(decoder).context("Could not decode image")
}
