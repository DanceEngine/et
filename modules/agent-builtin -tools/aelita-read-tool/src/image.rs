//! Image compression for conversation embedding.

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::{ImageFormat, ImageReader};
use tokio::task::spawn_blocking;

use aelita_tools_core::types::output::{ImageContent, ReadFileOutput};
use aelita_tools_core::util::image_compress::{
    FilterType, ReEncodeError, ReEncodeParams, re_encode_under_limit,
};
use aelita_tools_core::util::image_validate::{
    format_structurally_complete, transcode_to_endpoint_png,
};

/// Why [`compress_image_for_conversation`] could not produce a
/// model-embeddable image.
#[derive(Debug, thiserror::Error)]
pub enum CompressImageError {
    /// Pre-decode pixel-area cap exceeded.
    #[error("image dimensions {width}x{height} exceed the {limit_pixels} pixel decode limit")]
    PixelLimitExceeded {
        width: u32,
        height: u32,
        limit_pixels: u64,
    },
    /// Lowest quality / smallest dimension still exceeded the byte cap.
    #[error("compressed image still exceeds the {0}-byte conversation payload cap")]
    PayloadCapExceeded(usize),
    /// No recognised magic bytes, or the IO reader failed before header read.
    #[error("image format could not be detected")]
    FormatDetectionFailed,
    /// Format detected but pixel decode failed (CRC, IDAT truncation, ...).
    #[error("image decode failed: {0}")]
    DecodeFailed(String),
}

/// Max base64 size for an image embedded in the conversation.
pub const MAX_IMAGE_PAYLOAD_BYTES: usize = 768 * 1024;

/// Raw-byte budget derived from [`MAX_IMAGE_PAYLOAD_BYTES`].
pub const MAX_IMAGE_RAW_BYTES: usize = MAX_IMAGE_PAYLOAD_BYTES * 3 / 4;

/// Total pixel budget (w*h) for images sent to the model.
pub const MAX_IMAGE_PIXELS: u64 = 1_048_576;

/// Max pixel dimension (width or height) for images sent to the model.
pub const MAX_IMAGE_DIMENSION: u32 = 2000;

/// Floor dimension — re-encode gives up when `max_side` falls to or below this.
const MIN_IMAGE_DIMENSION: u32 = 128;

/// JPEG quality ladder for the read-file image compression path.
const READFILE_QUALITY_STEPS: &[u8] = &[85, 70, 50, 40];

/// Upper bound on decoded pixel count before refusing to decode.
const MAX_DECODE_PIXELS: u64 = 178_956_970;

struct CompressedImage {
    bytes: Vec<u8>,
    mime: String,
    original_dimensions: Option<(u32, u32)>,
    encoded_dimensions: Option<(u32, u32)>,
    original_bytes: usize,
    encoded_bytes: usize,
}

/// Resize and compress an image so its base64 form stays under
/// [`MAX_IMAGE_PAYLOAD_BYTES`].
pub fn compress_image_for_conversation(
    raw_bytes: Vec<u8>,
    original_mime: String,
) -> Result<(Vec<u8>, String), CompressImageError> {
    let result = compress_image_detailed(
        raw_bytes,
        original_mime,
        MAX_IMAGE_RAW_BYTES,
        MAX_IMAGE_PAYLOAD_BYTES,
    )?;
    Ok((result.bytes, result.mime))
}

/// [`compress_image_for_conversation`] off the async path, mapped to [`ReadFileOutput`].
pub async fn image_read_output(file_bytes: Vec<u8>, mime_type: String) -> ReadFileOutput {
    image_read_output_with_metadata(file_bytes, mime_type, true).await
}

/// [`image_read_output`] with optional dimension and byte-size metadata reporting (RF-04).
pub async fn image_read_output_with_metadata(
    file_bytes: Vec<u8>,
    mime_type: String,
    include_metadata: bool,
) -> ReadFileOutput {
    let encode_task = spawn_blocking(move || {
        compress_image_detailed(
            file_bytes,
            mime_type,
            MAX_IMAGE_RAW_BYTES,
            MAX_IMAGE_PAYLOAD_BYTES,
        )
    });
    let compressed = match encode_task.await {
        Ok(Ok(info)) => info,
        Ok(Err(e)) => {
            return ReadFileOutput::ImageSizeError(format!(
                "Could not embed image in conversation: {e}"
            ));
        }
        Err(e) => {
            tracing::warn!(error = %e, "image compression task panicked");
            return ReadFileOutput::ImageSizeError(
                "Image compression failed; see logs.".to_owned(),
            );
        }
    };
    let (
        original_width,
        original_height,
        encoded_width,
        encoded_height,
        original_bytes,
        encoded_bytes,
    ) = if include_metadata {
        (
            compressed.original_dimensions.map(|(w, _)| w),
            compressed.original_dimensions.map(|(_, h)| h),
            compressed.encoded_dimensions.map(|(w, _)| w),
            compressed.encoded_dimensions.map(|(_, h)| h),
            Some(compressed.original_bytes),
            Some(compressed.encoded_bytes),
        )
    } else {
        (None, None, None, None, None, None)
    };
    ReadFileOutput::ImageContent(ImageContent {
        data: STANDARD.encode(&compressed.bytes),
        mime_type: compressed.mime,
        annotations: None,
        uri: None,
        meta: None,
        original_width,
        original_height,
        encoded_width,
        encoded_height,
        original_bytes,
        encoded_bytes,
    })
}

fn read_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
}

fn compress_image_detailed(
    raw_bytes: Vec<u8>,
    original_mime: String,
    max_raw_bytes: usize,
    max_payload_bytes: usize,
) -> Result<CompressedImage, CompressImageError> {
    let original_bytes = raw_bytes.len();
    let original_dimensions = read_image_dimensions(&raw_bytes);

    let (raw_bytes, original_mime) = match transcode_to_endpoint_png(&raw_bytes) {
        Some(Ok(png)) => (png, "image/png".to_owned()),
        Some(Err(e)) => {
            tracing::warn!(
                error = %e,
                "non-native image format transcode to PNG failed; cannot embed image"
            );
            return Err(CompressImageError::DecodeFailed(format!(
                "non-native image format transcode failed: {e}"
            )));
        }
        None => (raw_bytes, original_mime),
    };

    let params = ReEncodeParams {
        max_bytes: max_raw_bytes,
        max_side_px: MAX_IMAGE_DIMENSION,
        max_pixels: MAX_IMAGE_PIXELS,
        min_side_px: MIN_IMAGE_DIMENSION,
        quality_steps: READFILE_QUALITY_STEPS,
        filter: FilterType::Lanczos3,
    };

    let post_transcode_dims = read_image_dimensions(&raw_bytes);
    let within_pixel_budget =
        post_transcode_dims.is_none_or(|(w, h)| !params.exceeds_dimension_caps(w, h));

    let passthrough_sendable = match image::guess_format(&raw_bytes) {
        Ok(format @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)) => {
            format_structurally_complete(format, &raw_bytes)
        }
        _ => false,
    };

    if (raw_bytes.len() * 4).div_ceil(3) <= max_payload_bytes
        && within_pixel_budget
        && passthrough_sendable
    {
        let encoded_bytes = raw_bytes.len();
        return Ok(CompressedImage {
            bytes: raw_bytes,
            mime: original_mime,
            original_dimensions: original_dimensions.or(post_transcode_dims),
            encoded_dimensions: post_transcode_dims.or(original_dimensions),
            original_bytes,
            encoded_bytes,
        });
    }

    let reader = match ImageReader::new(Cursor::new(&raw_bytes)).with_guessed_format() {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!("image format detection failed; cannot compress oversized image");
            return Err(CompressImageError::FormatDetectionFailed);
        }
    };

    if reader.format().is_none() {
        tracing::warn!("image format unknown; cannot compress oversized image");
        return Err(CompressImageError::FormatDetectionFailed);
    }

    if let Ok((w, h)) = reader.into_dimensions()
        && (w as u64) * (h as u64) > MAX_DECODE_PIXELS
    {
        tracing::warn!(
            width = w,
            height = h,
            "image exceeds {MAX_DECODE_PIXELS} px decode limit; cannot compress"
        );
        return Err(CompressImageError::PixelLimitExceeded {
            width: w,
            height: h,
            limit_pixels: MAX_DECODE_PIXELS,
        });
    }

    let img = match ImageReader::new(Cursor::new(&raw_bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.decode().ok())
    {
        Some(img) => img,
        None => {
            tracing::warn!("image decode failed; cannot compress oversized image");
            return Err(CompressImageError::DecodeFailed(
                "pixel decode returned no image".into(),
            ));
        }
    };

    let decoded_dims = (img.width(), img.height());
    let (buf, encoded_w, encoded_h, mime) = match re_encode_under_limit(&img, &params) {
        Ok(v) => v,
        Err(ReEncodeError::CouldNotFit { .. }) => {
            tracing::warn!("image re-encode could not fit under payload cap");
            return Err(CompressImageError::PayloadCapExceeded(max_payload_bytes));
        }
    };

    let encoded_bytes = buf.len();
    Ok(CompressedImage {
        bytes: buf,
        mime: mime.to_owned(),
        original_dimensions: original_dimensions.or(Some(decoded_dims)),
        encoded_dimensions: Some((encoded_w, encoded_h)),
        original_bytes,
        encoded_bytes,
    })
}
