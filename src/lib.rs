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
pub mod overlay;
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

/// The log subscriber: `filter` (from `RUST_LOG`), never finer than debug. At trace, rmcp prints
/// every request and response whole (tool arguments, base64 images among them) and the HTTP
/// libraries print what they send, so trace is cut off whatever `RUST_LOG` says.
pub fn log_subscriber<W>(filter: tracing_subscriber::EnvFilter, writer: W) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    use tracing_subscriber::layer::SubscriberExt;
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(writer))
        .with(filter)
        .with(tracing_subscriber::filter::LevelFilter::DEBUG)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn trace_is_never_logged() {
        let buf = Buf::default();
        let w = buf.clone();
        let sub = super::log_subscriber(tracing_subscriber::EnvFilter::new("trace"), move || w.clone());
        tracing::subscriber::with_default(sub, || {
            tracing::trace!(target: "rmcp::service", request = "iVBORw0KGgo-the-payload", "received request payload");
            tracing::debug!(target: "rmcp::service", "received request");
        });
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("received request"), "{out}");
        assert!(!out.contains("payload"), "{out}");
    }
}
