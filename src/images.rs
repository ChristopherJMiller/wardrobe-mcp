//! Fetching the image to save, as the extension does before it uploads.
//!
//! The extension fetches the image under the pointer with its own `Accept` header and uploads the
//! bytes exactly as served. It offers only images that are not SVG and whose shorter side is over
//! 200 px. This does the same from the server, without the browser's cookies, and adds the limits
//! a server needs: http(s) to public addresses only, at most [`MAX_IMAGE_BYTES`], an image type.

use std::time::Duration;

use sha2::{Digest, Sha256};
use url::Url;

use crate::extension::{IMAGE_ACCEPT, MIN_IMAGE_SIDE};
use crate::netguard;

pub const MAX_IMAGE_BYTES: usize = 15 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    /// The type it is uploaded as: the response's `Content-Type`, as `Response.blob()` keeps it.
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
}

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
        examine(bytes, &header_type)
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
}
