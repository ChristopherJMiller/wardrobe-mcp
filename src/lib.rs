//! wardrobe-mcp: the Whering browser extension's saves, as MCP tools.

pub mod auth;
pub mod config;
pub mod extension;
pub mod fingerprint;
pub mod firebase;
pub mod http;
pub mod images;
pub mod ledger;
pub mod metrics;
pub mod netguard;
pub mod product;
pub mod saver;
pub mod server;
pub mod whering;

/// The User-Agent for retailer fetches (product pages and images): honest, never a browser's.
/// Whering API calls send none of their own.
pub const USER_AGENT: &str = concat!(
    "wardrobe-mcp/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/ChristopherJMiller/wardrobe-mcp)"
);
