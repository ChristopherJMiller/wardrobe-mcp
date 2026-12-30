//! A few counters, served at `/metrics` in the Prometheus text format.

use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Default)]
pub struct Metrics {
    /// Whering API answers by class: ok, auth, client, server, transport.
    whering: Mutex<BTreeMap<&'static str, u64>>,
    /// Item results by destination and status.
    items: Mutex<BTreeMap<(String, String), u64>>,
    /// 1 when the last token refresh worked, 0 when the link is broken.
    link_ok: Mutex<Option<bool>>,
}

impl Metrics {
    pub fn whering(&self, class: &'static str) {
        *self
            .whering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(class)
            .or_default() += 1;
    }

    pub fn item(&self, destination: &str, status: &str) {
        *self
            .items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((destination.to_string(), status.to_string()))
            .or_default() += 1;
    }

    pub fn link(&self, ok: bool) {
        *self.link_ok.lock().unwrap_or_else(|e| e.into_inner()) = Some(ok);
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("# HELP wardrobe_whering_responses_total Whering API answers by class.\n");
        out.push_str("# TYPE wardrobe_whering_responses_total counter\n");
        for (class, n) in self.whering.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            out.push_str(&format!("wardrobe_whering_responses_total{{class=\"{class}\"}} {n}\n"));
        }
        out.push_str("# HELP wardrobe_items_total Items handled, by destination and result.\n");
        out.push_str("# TYPE wardrobe_items_total counter\n");
        for ((d, s), n) in self.items.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            out.push_str(&format!(
                "wardrobe_items_total{{destination=\"{d}\",status=\"{s}\"}} {n}\n"
            ));
        }
        if let Some(ok) = *self.link_ok.lock().unwrap_or_else(|e| e.into_inner()) {
            out.push_str("# HELP wardrobe_link_ok Whether the last Whering token refresh worked.\n");
            out.push_str("# TYPE wardrobe_link_ok gauge\n");
            out.push_str(&format!("wardrobe_link_ok {}\n", u8::from(ok)));
        }
        out
    }
}
