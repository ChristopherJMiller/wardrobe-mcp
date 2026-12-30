//! Saving images, one at a time, as the extension does when you click.
//!
//! Each item is the extension's single-item flow: fetch the image, upload it with the
//! destination's `resource_type`, then create the piece, the wishlist item or the moodboard
//! addition. Around that, what a batch needs:
//! - a person's pace: at least `min_gap` between items, across every call;
//! - caps per hour and per day, counted from the ledger, so they survive restarts;
//! - no repeats: an image already saved to the same place is skipped unless `force`;
//! - a time budget per call: items left when it runs out are reported as not attempted, and
//!   resending the same batch skips what was saved;
//! - one result per item; one failure does not stop the rest (a broken link does).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::Serialize;
use serde_json::Value as Json;
use tokio::sync::Mutex;
use url::Url;

use crate::extension::Destination;
use crate::images::{Image, ImageFetcher};
use crate::ledger::{Action, Entry, Ledger};
use crate::metrics::Metrics;
use crate::whering::{Whering, WheringError};

#[derive(Debug, Clone)]
pub struct Limits {
    pub min_gap: Duration,
    pub per_hour: usize,
    pub per_day: usize,
    pub per_call: usize,
    pub call_budget: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            min_gap: Duration::from_secs(5),
            per_hour: 60,
            per_day: 150,
            per_call: 10,
            call_budget: Duration::from_secs(45),
        }
    }
}

/// Where a batch goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Wardrobe,
    Wishlist { folder: String },
    Moodboard { id: String },
}

impl Target {
    pub fn destination(&self) -> Destination {
        match self {
            Target::Wardrobe => Destination::Wardrobe,
            Target::Wishlist { .. } => Destination::Wishlist,
            Target::Moodboard { .. } => Destination::Moodboard,
        }
    }

    fn key(&self) -> Option<&str> {
        match self {
            Target::Wardrobe => None,
            Target::Wishlist { folder } => Some(folder),
            Target::Moodboard { id } => Some(id),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ItemIn {
    pub image_url: String,
    pub shop_link: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Saved,
    WouldSave,
    Duplicate,
    Skipped,
    Failed,
    NotAttempted,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Saved => "saved",
            Status::WouldSave => "would_save",
            Status::Duplicate => "duplicate",
            Status::Skipped => "skipped",
            Status::Failed => "failed",
            Status::NotAttempted => "not_attempted",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub content_type: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemOut {
    pub image_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shop_link: Option<String>,
    pub status: Status,
    /// The new piece's or wishlist item's id, when Whering gave one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageInfo>,
    /// For a duplicate: when it was saved, and as what.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_before: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ItemOut {
    fn new(item: &ItemIn, status: Status) -> Self {
        ItemOut {
            image_url: item.image_url.clone(),
            shop_link: item.shop_link.clone(),
            status,
            id: None,
            image: None,
            saved_before: None,
            reason: None,
        }
    }

    fn because(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchOut {
    pub destination: Destination,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub dry_run: bool,
    pub results: Vec<ItemOut>,
    pub counts: std::collections::BTreeMap<&'static str, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub struct Saver {
    pub whering: Whering,
    pub images: ImageFetcher,
    pub ledger: Ledger,
    pub limits: Limits,
    pub metrics: Arc<Metrics>,
    /// Held for every Whering write; holds when the last one finished.
    gate: Mutex<Option<Instant>>,
}

/// Why a write may not start now.
enum Hold {
    Cap(String),
    Budget,
}

impl Saver {
    pub fn new(whering: Whering, images: ImageFetcher, ledger: Ledger, limits: Limits, metrics: Arc<Metrics>) -> Self {
        Saver {
            whering,
            images,
            ledger,
            limits,
            metrics,
            gate: Mutex::new(None),
        }
    }

    /// Writes counted against the caps: `(last hour, last 24 hours)`.
    pub fn usage(&self) -> (usize, usize) {
        let now = Utc::now();
        (
            self.ledger.sent_since(now, chrono::Duration::hours(1)).len(),
            self.ledger.sent_since(now, chrono::Duration::hours(24)).len(),
        )
    }

    /// `Err` with a message naming when the next write is allowed.
    fn check_caps(&self) -> Result<(), String> {
        let now = Utc::now();
        for (window, cap, name) in [
            (chrono::Duration::hours(1), self.limits.per_hour, "hourly"),
            (chrono::Duration::hours(24), self.limits.per_day, "daily"),
        ] {
            let sent = self.ledger.sent_since(now, window);
            if sent.len() >= cap {
                let frees = sent[sent.len() - cap] + window;
                return Err(format!(
                    "the {name} cap of {cap} saves is reached; the next one is allowed after {}",
                    frees.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                ));
            }
        }
        Ok(())
    }

    /// Wait for the pace gap, within the call's budget.
    async fn wait_turn(&self, last: &Option<Instant>, started: Instant) -> Result<(), Hold> {
        self.check_caps().map_err(Hold::Cap)?;
        let wait = last.map_or(Duration::ZERO, |t| {
            (t + self.limits.min_gap).saturating_duration_since(Instant::now())
        });
        // Leave room for the item itself (fetch, upload, create).
        if started.elapsed() + wait + Duration::from_secs(5).min(self.limits.call_budget / 4) > self.limits.call_budget
        {
            return Err(Hold::Budget);
        }
        tokio::time::sleep(wait).await;
        Ok(())
    }

    pub async fn save(
        &self,
        target: Target,
        items: Vec<ItemIn>,
        dry_run: bool,
        force: bool,
    ) -> Result<BatchOut, String> {
        let started = Instant::now();
        let dest = target.destination();
        if items.is_empty() {
            return Err("no items given".into());
        }
        if items.len() > self.limits.per_call {
            return Err(format!(
                "at most {} items per call; send the rest in another call",
                self.limits.per_call
            ));
        }
        let mut results: Vec<ItemOut> = Vec::with_capacity(items.len());
        let mut gate = self.gate.lock().await;
        let mut stop: Option<String> = None;

        for item in &items {
            let out = match &stop {
                Some(why) => ItemOut::new(item, Status::NotAttempted).because(why.clone()),
                None => {
                    let (out, halt) = self.one(&target, item, dry_run, force, &mut gate, started).await;
                    stop = halt;
                    out
                }
            };
            self.metrics.item(dest.name(), out.status.name());
            results.push(out);
        }
        drop(gate);

        let mut counts = std::collections::BTreeMap::new();
        for r in &results {
            *counts.entry(r.status.name()).or_insert(0) += 1;
        }
        let mut notes = Vec::new();
        if dest == Destination::Wardrobe && results.iter().any(|r| r.status == Status::Saved) {
            notes.push("New pieces are public in Whering by default, as when saved with the extension; change that in the app. Whering removes the background and fills in details on its side.");
        }
        if results.iter().any(|r| r.status == Status::NotAttempted) {
            notes.push("Some items were not attempted. Send the same batch again later: saved items are skipped as duplicates.");
        }
        Ok(BatchOut {
            destination: dest,
            target: target.key().map(str::to_string),
            dry_run,
            results,
            counts,
            note: (!notes.is_empty()).then(|| notes.join(" ")),
        })
    }

    /// One item. The second value, when set, stops the rest of the batch with that reason.
    async fn one(
        &self,
        target: &Target,
        item: &ItemIn,
        dry_run: bool,
        force: bool,
        gate: &mut Option<Instant>,
        started: Instant,
    ) -> (ItemOut, Option<String>) {
        let dest = target.destination();
        // The extension always has a shop link for the wardrobe and wishlists (the image's link,
        // or the page), and none for moodboards.
        let shop_link = match (dest, item.shop_link.as_deref().map(str::trim)) {
            (Destination::Moodboard, _) => None,
            (_, Some(s)) if Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) => Some(s.to_string()),
            (_, _) => {
                return (
                    ItemOut::new(item, Status::Skipped).because("needs a shop_link: the product page's http(s) URL"),
                    None,
                )
            }
        };
        let item = ItemIn {
            image_url: item.image_url.trim().to_string(),
            shop_link: shop_link.clone(),
        };
        let repeat = |e: Entry| {
            let mut out =
                ItemOut::new(&item, Status::Duplicate).because("already saved here; pass force to save it again");
            out.saved_before = Some(serde_json::json!({"at": e.at, "id": e.id}));
            out
        };
        if !force {
            if let Some(e) =
                self.ledger
                    .find_saved(dest, target.key(), Some(&item.image_url), None, shop_link.as_deref())
            {
                return (repeat(e), None);
            }
        }
        let image = match self.images.fetch(&item.image_url).await {
            Ok(i) => i,
            Err(e) => return (ItemOut::new(&item, Status::Skipped).because(e.to_string()), None),
        };
        let info = ImageInfo {
            width: image.width,
            height: image.height,
            content_type: image.content_type.clone(),
            bytes: image.bytes.len(),
        };
        if !force {
            if let Some(e) = self
                .ledger
                .find_saved(dest, target.key(), None, Some(&image.sha256), shop_link.as_deref())
            {
                let mut out = repeat(e);
                out.image = Some(info);
                return (out, None);
            }
        }
        if dry_run {
            let mut out = ItemOut::new(&item, Status::WouldSave);
            out.image = Some(info);
            return (out, None);
        }
        match self.wait_turn(gate, started).await {
            Ok(()) => {}
            Err(Hold::Cap(why)) => {
                return (
                    ItemOut::new(&item, Status::NotAttempted).because(why.clone()),
                    Some(why),
                )
            }
            Err(Hold::Budget) => {
                let why = "this call's time budget ran out".to_string();
                return (
                    ItemOut::new(&item, Status::NotAttempted).because(why.clone()),
                    Some(why),
                );
            }
        }
        let sha = image.sha256.clone();
        let result = self.send(target, &item, image).await;
        *gate = Some(Instant::now());
        let mut entry = Entry {
            at: Utc::now(),
            action: Action::Save,
            destination: dest,
            target: target.key().map(str::to_string),
            source_url: Some(item.image_url.clone()),
            shop_link: shop_link.clone(),
            sha256: Some(sha),
            ok: false,
            id: None,
            error: None,
        };
        let (mut out, halt) = match result {
            Ok(id) => {
                entry.ok = true;
                entry.id = id.clone();
                let mut out = ItemOut::new(&item, Status::Saved);
                out.id = id;
                (out, None)
            }
            Err(e) => {
                entry.error = Some(e.to_string());
                let halt = e
                    .is_link_failure()
                    .then(|| format!("the Whering link is broken ({e}); nothing more was sent"));
                (ItemOut::new(&item, Status::Failed).because(e.to_string()), halt)
            }
        };
        out.image = Some(info);
        if let Err(e) = self.ledger.append(entry) {
            tracing::error!(error = %e, "ledger write failed");
            let why = format!("could not record this in the ledger ({e}); stopping so nothing is saved twice");
            out.reason = Some(match out.reason.take() {
                Some(r) => format!("{r}; {why}"),
                None => why.clone(),
            });
            return (out, Some(why));
        }
        (out, halt)
    }

    /// The extension's calls for one image. Returns the created item's id, when there is one.
    async fn send(&self, target: &Target, item: &ItemIn, image: Image) -> Result<Option<String>, WheringError> {
        let dest = target.destination();
        let uploaded = self
            .whering
            .upload_single_image(dest, image.bytes, &image.content_type)
            .await?;
        let shop = item.shop_link.as_deref().unwrap_or_default();
        let created = match target {
            Target::Wardrobe => self.whering.create_piece(&uploaded, shop).await?,
            Target::Wishlist { folder } => self.whering.create_wishlist_item(folder, shop, &uploaded).await?,
            Target::Moodboard { id } => self.whering.update_moodboard(id, &uploaded).await?,
        };
        Ok(match target {
            Target::Moodboard { .. } => None,
            _ => created["id"].as_str().map(str::to_string),
        })
    }

    /// Create a wishlist folder or a moodboard: paced and capped like a save.
    pub async fn create(&self, kind: Action, name: &str) -> Result<Json, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            return Err("a name of 1 to 100 characters is needed".into());
        }
        let started = Instant::now();
        let mut gate = self.gate.lock().await;
        match self.wait_turn(&gate, started).await {
            Ok(()) => {}
            Err(Hold::Cap(why)) => return Err(why),
            Err(Hold::Budget) => return Err("busy with another batch; try again in a moment".into()),
        }
        let (dest, result) = match kind {
            Action::CreateFolder => (Destination::Wishlist, self.whering.create_wishlist_folder(name).await),
            Action::CreateMoodboard => (Destination::Moodboard, self.whering.create_moodboard(name).await),
            Action::Save => return Err("not a creation".into()),
        };
        *gate = Some(Instant::now());
        drop(gate);
        let id = result.as_ref().ok().and_then(|b| b["id"].as_str().map(str::to_string));
        self.ledger
            .append(Entry {
                at: Utc::now(),
                action: kind,
                destination: dest,
                target: Some(name.to_string()),
                source_url: None,
                shop_link: None,
                sha256: None,
                ok: result.is_ok(),
                id,
                error: result.as_ref().err().map(|e| e.to_string()),
            })
            .map_err(|e| format!("could not record this in the ledger: {e}"))?;
        result.map_err(|e| e.to_string())
    }
}
