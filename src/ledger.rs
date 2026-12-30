//! The server's own record of what it sent to Whering.
//!
//! Whering offers the extension no way to list a wardrobe, so this is how a resent batch avoids
//! duplicates: a saved image (by its URL and shop link, by its bytes' hash, or by the caller's
//! `external_id`) is not saved to the same place again unless asked. It is also what the hourly
//! and daily caps count, and what marks the pieces in `list_wardrobe` that this server saved.
//!
//! One JSON object per line in `ledger.jsonl`, appended and flushed per entry. It never holds image
//! data or a file's download URL: a base64 or file save is recorded by its hash (and the file's
//! name).

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::extension::Destination;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Save,
    CreateFolder,
    CreateMoodboard,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at: DateTime<Utc>,
    pub action: Action,
    pub destination: Destination,
    /// The wishlist folder's name or the moodboard's id; none for the wardrobe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Where the image came from: `url`, `base64` or `file`. Entries from before there was a
    /// choice have none, and were URLs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The image URL, for a `url` save only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// The attached file's name, for a `file` save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// The caller's own id for the item, such as `WRD-0005`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shop_link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub ok: bool,
    /// What Whering created: the piece's, wishlist item's or moodboard's id, when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct Ledger {
    path: PathBuf,
    entries: Mutex<Vec<Entry>>,
}

impl Ledger {
    /// Open (or start) `dir/ledger.jsonl`. A damaged line stops startup rather than being dropped.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("cannot create {}: {e}", dir.display()))?;
        let path = dir.join("ledger.jsonl");
        let mut entries = Vec::new();
        if path.exists() {
            let f = std::fs::File::open(&path).map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
            for (n, line) in BufReader::new(f).lines().enumerate() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                let e: Entry = serde_json::from_str(&line)
                    .map_err(|e| anyhow::anyhow!("{} line {}: {e}", path.display(), n + 1))?;
                entries.push(e);
            }
        }
        // Writable now, not at the first save.
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))?;
        Ok(Ledger {
            path,
            entries: Mutex::new(entries),
        })
    }

    pub fn append(&self, e: Entry) -> anyhow::Result<()> {
        let line = serde_json::to_string(&e)?;
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let mut f = OpenOptions::new().append(true).open(&self.path)?;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_data()?;
        entries.push(e);
        Ok(())
    }

    /// A successful save of the same image (same URL and shop link, or same bytes and shop link)
    /// to the same place.
    pub fn find_saved(
        &self,
        destination: Destination,
        target: Option<&str>,
        source_url: Option<&str>,
        sha256: Option<&str>,
        shop_link: Option<&str>,
    ) -> Option<Entry> {
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries
            .iter()
            .rev()
            .find(|e| {
                e.ok && e.action == Action::Save
                    && e.destination == destination
                    && e.target.as_deref() == target
                    && e.shop_link.as_deref() == shop_link
                    && ((source_url.is_some() && e.source_url.as_deref() == source_url)
                        || (sha256.is_some() && e.sha256.as_deref() == sha256))
            })
            .cloned()
    }

    /// The latest successful save to the same place under the same `external_id`, whatever its
    /// image or shop link.
    pub fn find_external(&self, destination: Destination, target: Option<&str>, external_id: &str) -> Option<Entry> {
        self.latest(|e| {
            e.destination == destination
                && e.target.as_deref() == target
                && e.external_id.as_deref() == Some(external_id)
        })
    }

    /// The successful wardrobe save that created piece `id`.
    pub fn find_piece(&self, id: &str) -> Option<Entry> {
        self.latest(|e| e.destination == Destination::Wardrobe && e.id.as_deref() == Some(id))
    }

    /// Every successful save, oldest first.
    pub fn saves(&self) -> Vec<Entry> {
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries
            .iter()
            .filter(|e| e.ok && e.action == Action::Save)
            .cloned()
            .collect()
    }

    fn latest(&self, hit: impl Fn(&Entry) -> bool) -> Option<Entry> {
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries
            .iter()
            .rev()
            .find(|e| e.ok && e.action == Action::Save && hit(e))
            .cloned()
    }

    /// When each action that reached Whering happened, within `window` of `now`, oldest first.
    pub fn sent_since(&self, now: DateTime<Utc>, window: Duration) -> Vec<DateTime<Utc>> {
        let since = now - window;
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.iter().filter(|e| e.at > since).map(|e| e.at).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(at: DateTime<Utc>, url: &str, sha: &str, ok: bool) -> Entry {
        Entry {
            at,
            action: Action::Save,
            destination: Destination::Wardrobe,
            target: None,
            source: Some("url".into()),
            source_url: Some(url.into()),
            file_name: None,
            external_id: None,
            shop_link: Some("https://shop.example/p".into()),
            sha256: Some(sha.into()),
            ok,
            id: ok.then(|| "piece1".into()),
            error: None,
        }
    }

    #[test]
    fn external_ids_and_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let l = Ledger::open(dir.path()).unwrap();
        let mut a = entry(now, "https://i/a.jpg", "aa", true);
        a.external_id = Some("WRD-0005".into());
        a.id = Some("p7".into());
        l.append(a).unwrap();
        let mut failed = entry(now, "https://i/b.jpg", "bb", false);
        failed.external_id = Some("WRD-0006".into());
        l.append(failed).unwrap();
        let w = Destination::Wardrobe;
        assert_eq!(l.find_external(w, None, "WRD-0005").unwrap().id.as_deref(), Some("p7"));
        assert!(l.find_external(w, None, "WRD-0006").is_none());
        assert!(l.find_external(Destination::Wishlist, Some("F"), "WRD-0005").is_none());
        assert_eq!(l.find_piece("p7").unwrap().sha256.as_deref(), Some("aa"));
        assert!(l.find_piece("p8").is_none());
        assert_eq!(l.saves().len(), 1);
    }

    #[test]
    fn reads_lines_written_before_the_new_fields() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ledger.jsonl"),
            r#"{"at":"2026-12-28T10:00:00Z","action":"save","destination":"wardrobe","source_url":"https://i/a.jpg","shop_link":"https://s/p","sha256":"aa","ok":true,"id":"p1"}
"#,
        )
        .unwrap();
        let l = Ledger::open(dir.path()).unwrap();
        let e = l.find_piece("p1").unwrap();
        assert_eq!((e.source, e.external_id), (None, None));
    }

    #[test]
    fn survives_a_restart_and_finds_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        {
            let l = Ledger::open(dir.path()).unwrap();
            l.append(entry(now - Duration::hours(2), "https://i/a.jpg", "aa", true))
                .unwrap();
            l.append(entry(now - Duration::minutes(5), "https://i/b.jpg", "bb", false))
                .unwrap();
        }
        let l = Ledger::open(dir.path()).unwrap();
        let shop = Some("https://shop.example/p");
        let w = Destination::Wardrobe;
        assert!(l.find_saved(w, None, Some("https://i/a.jpg"), None, shop).is_some());
        assert!(l
            .find_saved(w, None, Some("https://other/x.jpg"), Some("aa"), shop)
            .is_some());
        // A failed save is not a repeat.
        assert!(l
            .find_saved(w, None, Some("https://i/b.jpg"), Some("bb"), shop)
            .is_none());
        // Another shop link, or another destination, is not a repeat.
        assert!(l
            .find_saved(w, None, Some("https://i/a.jpg"), None, Some("https://x/"))
            .is_none());
        assert!(l
            .find_saved(Destination::Wishlist, Some("F"), Some("https://i/a.jpg"), None, shop)
            .is_none());
        assert_eq!(l.sent_since(now, Duration::hours(1)).len(), 1);
        assert_eq!(l.sent_since(now, Duration::hours(24)).len(), 2);
    }

    #[test]
    fn a_damaged_line_stops_startup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ledger.jsonl"), "{not json\n").unwrap();
        assert!(Ledger::open(dir.path()).is_err());
    }
}
