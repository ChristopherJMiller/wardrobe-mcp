//! What the Whering browser extension does, pinned from its code.
//!
//! wardrobe-mcp makes only the calls that "Whering: Save to Wardrobe, Wishlist & Moodboard"
//! (Chrome Web Store id [`EXTENSION_ID`]) makes, with the same bodies. The values here were read
//! from version [`EXTENSION_VERSION`]; `extension/fingerprint.json` pins the rest of its API
//! client, and `wardrobe-mcp extension-check` fails when the published extension differs.

use serde::{Deserialize, Serialize};

pub const EXTENSION_ID: &str = "kjdgcemdlnbdohbcmnamlnnfkjoijfol";
pub const EXTENSION_VERSION: &str = "3.0.5";

/// The API client's base (`Dt.apiUrl`).
pub const API_BASE: &str = "https://api.whering.co.uk/app/v1/";

/// The extension's Firebase web config (public client values, shipped in the extension).
pub const FIREBASE_API_KEY: &str = "AIzaSyB-q8zrBPXb75HgvzD5brgH84Qj0TvvMsg";
pub const FIREBASE_PROJECT: &str = "whering";
pub const IDENTITY_TOOLKIT: &str = "https://identitytoolkit.googleapis.com/v1/";
pub const SECURE_TOKEN: &str = "https://securetoken.googleapis.com/v1/";

/// The `Accept` header the extension fetches an image with before uploading it.
pub const IMAGE_ACCEPT: &str = "image/avif,image/webp,image/apng,image/*,*/*;q=0.8";

/// The content script offers to save an image only when its shorter side is over this many pixels.
pub const MIN_IMAGE_SIDE: u32 = 200;

/// The extension lists wishlist folders and moodboards with `page=0&limit=10`.
pub const LIST_PAGE_SIZE: u32 = 10;

/// The page the extension opens to sign in. After sign-in the web app sends the browser to
/// `chrome-extension://<id>/index.html?authCode=<code>`.
pub fn login_url() -> String {
    format!("https://app.whering.co.uk/login?extensionLogin=true&extensionType=chrome&id={EXTENSION_ID}")
}

/// Where an image is saved. Each is one of the extension's three destinations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Destination {
    Wardrobe,
    Wishlist,
    Moodboard,
}

impl Destination {
    /// The upload's `resource_type`, as the extension maps it.
    pub fn resource_type(self) -> &'static str {
        match self {
            Destination::Wardrobe => "piece",
            Destination::Wishlist => "wishlist",
            Destination::Moodboard => "moodboard",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Destination::Wardrobe => "wardrobe",
            Destination::Wishlist => "wishlist",
            Destination::Moodboard => "moodboard",
        }
    }
}
