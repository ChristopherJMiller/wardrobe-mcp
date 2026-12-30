//! Getting the image to save, as the extension does before it uploads.
//!
//! The extension fetches the image under the pointer with its own `Accept` header and uploads the
//! bytes exactly as served. It offers only images that are not SVG and whose shorter side is over
//! 200 px. This does the same from the server, without the browser's cookies, and adds the limits
//! a server needs: http(s) to public addresses only, at most [`MAX_IMAGE_BYTES`], an image type.
//!
//! Two more sources replace only the fetch: an image sent as base64 ([`decode_base64`]), and a file
//! the user attached in ChatGPT, downloaded from its signed URL ([`ImageFetcher::fetch_file`]) with
//! the same guards as an image URL. Those must be JPEG, PNG or WebP, judged from the bytes alone
//! ([`examine_upload`]): a data URI's or a file's stated type is ignored. Nothing here logs, and no
//! error quotes the data or a URL.

use std::time::Duration;

use base64::engine::general_purpose::{GeneralPurpose, PAD_INDIFFERENT};
use base64::engine::GeneralPurposeConfig;
use base64::{alphabet, Engine};
use sha2::{Digest, Sha256};
use url::Url;

use crate::extension::{IMAGE_ACCEPT, MIN_IMAGE_SIDE};
use crate::netguard;

pub const MAX_IMAGE_BYTES: usize = 15 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    /// The type it is uploaded as: the response's `Content-Type`, as `Response.blob()` keeps it;
    /// for base64 and files, the type the bytes are.
    pub content_type: String,
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    #[error("{0}")]
    BadUrl(String),
    #[error("the image server answered HTTP {0}")]
    Http(u16),
    #[error("could not fetch the image: {0}")]
    Transport(String),
    #[error("the URL is not an image (it is {0})")]
    NotImage(String),
    #[error("the image is an SVG, which the extension does not save")]
    Svg,
    #[error("the image is larger than {} MB", MAX_IMAGE_BYTES / 1024 / 1024)]
    TooLarge,
    #[error(
        "the image is {width}x{height}; the extension saves only images over {MIN_IMAGE_SIDE} px on the shorter side"
    )]
    TooSmall { width: u32, height: u32 },
    #[error("the image's format or size could not be read")]
    Unreadable,
    /// Base64 that does not decode. The detail names a position, never the data.
    #[error("image_base64 is not valid base64: {0}")]
    BadBase64(String),
    #[error("the image is {0}; an image sent as base64 or as a file must be JPEG, PNG or WebP")]
    Unsupported(&'static str),
    #[error("the data is not a JPEG, PNG or WebP image")]
    NotUploadable,
}

/// Padding optional, trailing bits tolerated: what scripts and assistants write varies.
const LENIENT: GeneralPurposeConfig = PAD_INDIFFERENT.with_decode_allow_trailing_bits(true);
const STANDARD_LENIENT: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, LENIENT);
const URL_SAFE_LENIENT: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, LENIENT);

pub struct ImageFetcher {
    http: reqwest::Client,
    allow_loopback: bool,
}

impl ImageFetcher {
    pub fn new(user_agent: &str) -> Self {
        Self::build(user_agent, false)
    }

    /// For tests: lets 127.0.0.1 through, so a local fake retailer can serve images.
    pub fn for_tests() -> Self {
        Self::build("wardrobe-mcp-tests", true)
    }

    fn build(user_agent: &str, allow_loopback: bool) -> Self {
        ImageFetcher {
            http: netguard::client(user_agent, Duration::from_secs(30), allow_loopback),
            allow_loopback,
        }
    }

    pub async fn fetch(&self, raw: &str) -> Result<Image, ImageError> {
        let (bytes, header_type) = self.download(raw).await?;
        examine(bytes, &header_type)
    }

    /// A file the user attached, from its download URL. That URL is signed: it goes nowhere but
    /// this request, and errors leave it out. The guards are an image URL's; the type is judged
    /// from the bytes alone.
    pub async fn fetch_file(&self, download_url: &str) -> Result<Image, ImageError> {
        let (bytes, _) = self.download(download_url).await?;
        examine_upload(bytes)
    }

    /// The bytes at `raw` (public http(s) only, at most [`MAX_IMAGE_BYTES`]) and their
    /// `Content-Type`, lowercased.
    async fn download(&self, raw: &str) -> Result<(Vec<u8>, String), ImageError> {
        let url = Url::parse(raw.trim()).map_err(|e| ImageError::BadUrl(format!("not a URL: {e}")))?;
        netguard::check_url(&url, self.allow_loopback).map_err(ImageError::BadUrl)?;
        let mut resp = self
            .http
            .get(url)
            .header(reqwest::header::ACCEPT, IMAGE_ACCEPT)
            .send()
            .await
            .map_err(|e| ImageError::Transport(e.without_url().to_string()))?;
        if !resp.status().is_success() {
            return Err(ImageError::Http(resp.status().as_u16()));
        }
        if resp.content_length().is_some_and(|n| n as usize > MAX_IMAGE_BYTES) {
            return Err(ImageError::TooLarge);
        }
        let header_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| ImageError::Transport(e.without_url().to_string()))?
        {
            if bytes.len() + chunk.len() > MAX_IMAGE_BYTES {
                return Err(ImageError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((bytes, header_type))
    }
}

/// Check fetched bytes and settle the type they are uploaded as.
pub fn examine(bytes: Vec<u8>, header_type: &str) -> Result<Image, ImageError> {
    let essence = header_type.split(';').next().unwrap_or("").trim();
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]).to_ascii_lowercase();
    if essence == "image/svg+xml" || head.trim_start().starts_with("<svg") || head.contains("<svg") {
        return Err(ImageError::Svg);
    }
    let sniffed = imagesize::image_type(&bytes).ok();
    let content_type = if essence.starts_with("image/") {
        header_type.to_string()
    } else if let Some(t) = sniffed.and_then(mime_of) {
        // Served as something else (often application/octet-stream): name what it is.
        t.to_string()
    } else {
        return Err(ImageError::NotImage(if essence.is_empty() {
            "untyped".into()
        } else {
            essence.to_string()
        }));
    };
    measure(bytes, content_type)
}

/// Check bytes sent as base64 or as a file: JPEG, PNG or WebP by their own signature (any stated
/// type is ignored), at most [`MAX_IMAGE_BYTES`], over 200 px on the shorter side.
pub fn examine_upload(bytes: Vec<u8>) -> Result<Image, ImageError> {
    use imagesize::ImageType as T;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    let content_type = match imagesize::image_type(&bytes) {
        Ok(T::Jpeg) => "image/jpeg",
        Ok(T::Png) => "image/png",
        Ok(T::Webp) => "image/webp",
        Ok(other) => return Err(ImageError::Unsupported(format_name(other))),
        Err(_) => {
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]).to_ascii_lowercase();
            if head.contains("<svg") {
                return Err(ImageError::Unsupported("an SVG"));
            }
            return Err(ImageError::NotUploadable);
        }
    };
    measure(bytes, content_type.to_string())
}

/// The size rule and the hash, for bytes whose upload type is settled.
fn measure(bytes: Vec<u8>, content_type: String) -> Result<Image, ImageError> {
    let size = imagesize::blob_size(&bytes).map_err(|_| ImageError::Unreadable)?;
    let (width, height) = (size.width as u32, size.height as u32);
    if width.min(height) <= MIN_IMAGE_SIDE {
        return Err(ImageError::TooSmall { width, height });
    }
    let sha256 = hex::encode(Sha256::digest(&bytes));
    Ok(Image {
        bytes,
        content_type,
        width,
        height,
        sha256,
    })
}

/// An image sent as base64: plain, or a `data:<type>;base64,` URI (whose type is ignored).
/// Whitespace anywhere and missing padding are fine, and so is the URL-safe alphabet. The string
/// is taken by value and worked on in place, so a large one is not copied.
pub fn decode_base64(mut text: String) -> Result<Image, ImageError> {
    let lead = text.len() - text.trim_start().len();
    text.drain(..lead);
    if text.get(..5).is_some_and(|h| h.eq_ignore_ascii_case("data:")) {
        // The header is short, and base64 holds no comma.
        let Some(comma) = text.find(',') else {
            return Err(ImageError::BadBase64(
                "a data: URI needs a comma before its data (data:image/png;base64,...)".into(),
            ));
        };
        if !text[..comma].trim_end().to_ascii_lowercase().ends_with(";base64") {
            return Err(ImageError::BadBase64(
                "a data: URI must say ;base64 before the comma (data:image/png;base64,...)".into(),
            ));
        }
        text.drain(..=comma);
    }
    text.retain(|c| !c.is_ascii_whitespace());
    if text.is_empty() {
        return Err(ImageError::BadBase64("there is no data".into()));
    }
    // Four characters carry three bytes: refuse an oversize image before decoding it.
    if text.trim_end_matches('=').len() / 4 * 3 > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    let engine = if text.contains(['-', '_']) {
        &URL_SAFE_LENIENT
    } else {
        &STANDARD_LENIENT
    };
    let bytes = engine
        .decode(text.as_bytes())
        .map_err(|e| ImageError::BadBase64(e.to_string()))?;
    drop(text);
    examine_upload(bytes)
}

/// How a refused format is named.
fn format_name(t: imagesize::ImageType) -> &'static str {
    use imagesize::ImageType as T;
    match t {
        T::Gif => "a GIF",
        T::Heif(imagesize::Compression::Av1) => "an AVIF",
        T::Heif(_) => "a HEIF",
        T::Bmp => "a BMP",
        T::Tiff => "a TIFF",
        T::Ico => "an icon",
        _ => "not JPEG, PNG or WebP",
    }
}

fn mime_of(t: imagesize::ImageType) -> Option<&'static str> {
    use imagesize::ImageType as T;
    Some(match t {
        T::Jpeg => "image/jpeg",
        T::Png => "image/png",
        T::Gif => "image/gif",
        T::Webp => "image/webp",
        T::Heif(imagesize::Compression::Av1) => "image/avif",
        T::Heif(_) => "image/heif",
        T::Bmp => "image/bmp",
        T::Tiff => "image/tiff",
        _ => return None,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PNG header: enough for the size check.
    pub fn png(width: u32, height: u32) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        v.extend(width.to_be_bytes());
        v.extend(height.to_be_bytes());
        v.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        v
    }

    /// A JPEG's start and frame header (SOF0).
    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut v = vec![0xff, 0xd8, 0xff, 0xe0, 0, 16];
        v.extend(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        v.extend([0xff, 0xc0, 0, 17, 8]);
        v.extend(height.to_be_bytes());
        v.extend(width.to_be_bytes());
        v.extend([3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        v
    }

    /// A WebP (VP8X) header.
    fn webp(width: u32, height: u32) -> Vec<u8> {
        let mut v = b"RIFF".to_vec();
        v.extend(30u32.to_le_bytes());
        v.extend(b"WEBPVP8X");
        v.extend(10u32.to_le_bytes());
        v.extend([0, 0, 0, 0]);
        v.extend(&(width - 1).to_le_bytes()[..3]);
        v.extend(&(height - 1).to_le_bytes()[..3]);
        v
    }

    fn gif(width: u16, height: u16) -> Vec<u8> {
        let mut v = b"GIF89a".to_vec();
        v.extend(width.to_le_bytes());
        v.extend(height.to_le_bytes());
        v.extend([0, 0, 0]);
        v
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn checks() {
        let ok = examine(png(400, 533), "image/png").unwrap();
        assert_eq!((ok.width, ok.height, ok.content_type.as_str()), (400, 533, "image/png"));
        assert_eq!(ok.sha256.len(), 64);
        assert_eq!(
            examine(png(400, 200), "image/png").unwrap_err(),
            ImageError::TooSmall {
                width: 400,
                height: 200
            }
        );
        assert_eq!(
            examine(png(201, 999), "application/octet-stream").unwrap().content_type,
            "image/png"
        );
        assert_eq!(
            examine(b"<svg xmlns='x'/>".to_vec(), "image/svg+xml").unwrap_err(),
            ImageError::Svg
        );
        assert_eq!(
            examine(b"<html>hi</html>".to_vec(), "text/html; charset=utf-8").unwrap_err(),
            ImageError::NotImage("text/html".into())
        );
        assert_eq!(
            examine(b"garbage".to_vec(), "image/jpeg").unwrap_err(),
            ImageError::Unreadable
        );
    }

    #[test]
    fn uploads_are_judged_by_their_bytes() {
        for (bytes, t, w) in [
            (png(400, 533), "image/png", 400),
            (jpeg(640, 480), "image/jpeg", 640),
            (webp(300, 900), "image/webp", 300),
        ] {
            let i = examine_upload(bytes).unwrap();
            assert_eq!((i.content_type.as_str(), i.width), (t, w));
        }
        assert_eq!(
            examine_upload(gif(400, 400)).unwrap_err(),
            ImageError::Unsupported("a GIF")
        );
        assert_eq!(
            examine_upload(b"<?xml version='1.0'?><svg/>".to_vec()).unwrap_err(),
            ImageError::Unsupported("an SVG")
        );
        assert_eq!(
            examine_upload(b"hello there".to_vec()).unwrap_err(),
            ImageError::NotUploadable
        );
        assert!(matches!(
            examine_upload(webp(150, 900)).unwrap_err(),
            ImageError::TooSmall { width: 150, .. }
        ));
        let mut big = png(400, 400);
        big.resize(MAX_IMAGE_BYTES + 1, 0);
        assert_eq!(examine_upload(big).unwrap_err(), ImageError::TooLarge);
    }

    #[test]
    fn base64_in_its_usual_shapes() {
        let mut bytes = png(400, 533);
        // 34 bytes, so the base64 ends in padding.
        bytes.push(0);
        let plain = b64(&bytes);
        let want = examine_upload(bytes.clone()).unwrap().sha256;
        let unpadded = plain.trim_end_matches('=').to_string();
        assert_ne!(unpadded, plain, "the sample needs padding to test its absence");
        let wrapped: String = plain
            .as_bytes()
            .chunks(8)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("\n  ");
        let url_safe = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes);
        for text in [
            plain.clone(),
            unpadded,
            format!("  {wrapped}\r\n"),
            format!("data:image/png;base64,{plain}"),
            // The stated type is ignored for the bytes'.
            format!("DATA:image/gif;BASE64,{plain}"),
            format!("data:;base64,{wrapped}"),
            url_safe,
        ] {
            let i = decode_base64(text.clone()).unwrap_or_else(|e| panic!("{text:?}: {e}"));
            assert_eq!(
                (i.sha256.as_str(), i.content_type.as_str()),
                (want.as_str(), "image/png")
            );
        }
    }

    #[test]
    fn base64_that_is_refused() {
        let bad = |s: &str| decode_base64(s.to_string()).unwrap_err();
        assert!(matches!(bad("not base64 at all!"), ImageError::BadBase64(_)));
        assert!(matches!(bad("   "), ImageError::BadBase64(_)));
        assert!(matches!(bad("data:image/png,iVBORw0KGgo"), ImageError::BadBase64(m) if m.contains(";base64")));
        assert!(matches!(bad("data:image/png;base64"), ImageError::BadBase64(m) if m.contains("comma")));
        assert_eq!(bad(&b64(&gif(400, 400))), ImageError::Unsupported("a GIF"));
        assert!(matches!(bad(&b64(&png(100, 900))), ImageError::TooSmall { .. }));
        // Refused from the text's length, before anything is decoded.
        assert_eq!(bad(&"A".repeat(MAX_IMAGE_BYTES / 3 * 4 + 8)), ImageError::TooLarge);
        // A decode error names a position, not the data.
        let e = bad(&format!("{}*{}", "Q".repeat(50), "Q".repeat(50))).to_string();
        assert!(!e.contains("QQQQ"), "{e}");
    }
}
