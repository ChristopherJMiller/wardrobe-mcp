//! Saving images, one at a time, as the extension does when you click.
//!
//! Each item is the extension's single-item flow: get the image, upload it with the
//! destination's `resource_type`, then create the piece, the wishlist item or the moodboard
//! addition. The image comes from exactly one of a URL (fetched, as the extension does), base64
//! sent in the call, or a file the user attached in ChatGPT (downloaded from its signed URL); only
//! the getting differs. Around that, what a batch needs:
//! - a person's pace: at least `min_gap` between items, across every call;
//! - caps per hour and per day, counted from the ledger, so they survive restarts;
//! - no repeats: an image already saved to the same place (by URL, by its bytes' hash, or by the
//!   caller's `external_id`) is skipped unless `force`;
//! - a time budget per call: items left when it runs out are reported as not attempted, and
//!   resending the same batch skips what was saved;
//! - one result per item; one failure does not stop the rest (a broken link does).
//!
//! An item names an attached file by its index or by its `file_name` or `file_id`; a value that is
//! none of these (a path on the assistant's side, a negative number) is that item's error, with
//! what `image_file` is for. An item may also give the image's `sha256`: the bytes got are checked
//! against it before anything else, dry runs included, and a mismatch saves nothing.
//!
//! What goes back, into the ledger or into metrics never holds base64 or a file's download URL: a
//! base64 item is described by `"source": "base64"` and its image's type, size and hash, and a file
//! by its index, id and name.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value as Json;
use tokio::sync::Mutex;
use url::Url;

use crate::extension::Destination;
use crate::images::{self, Image, ImageError, ImageFetcher};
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

/// A file the user attached in ChatGPT, as the Apps SDK passes it to a tool (`openai/fileParams`).
/// `download_url` is a short-lived signed URL: it is fetched, and never shown, recorded or logged.
#[derive(Clone, Deserialize)]
pub struct ChatFile {
    pub download_url: String,
    pub file_id: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
}

impl fmt::Debug for ChatFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatFile")
            .field("download_url", &"<signed URL>")
            .field("file_id", &self.file_id)
            .field("mime_type", &self.mime_type)
            .field("file_name", &self.file_name)
            .finish()
    }
}

/// How an item names one of the call's attached files: its index (from 0), or its `file_name` or
/// `file_id`. Any other JSON value is read too, as what it is, so that a mistyped `image_file` is
/// that item's error (saying what `image_file` is for) and not the whole call's.
#[derive(Clone, PartialEq, Eq)]
pub enum FileRef {
    Index(u64),
    Name(String),
    /// Neither: what it is, as a reason says it ("-1, a negative number", "an object").
    Other(String),
}

impl<'de> Deserialize<'de> for FileRef {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match Json::deserialize(d)? {
            Json::Number(n) => match (n.as_u64(), n.as_i64()) {
                (Some(i), _) => FileRef::Index(i),
                (None, Some(_)) => FileRef::Other(format!("{n}, a negative number")),
                (None, None) => FileRef::Other(format!("{n}, a decimal number")),
            },
            Json::String(s) => FileRef::Name(s),
            Json::Bool(b) => FileRef::Other(format!("{b}, a boolean")),
            Json::Null => FileRef::Other("null".into()),
            Json::Array(_) => FileRef::Other("an array".into()),
            Json::Object(_) => FileRef::Other("an object".into()),
        })
    }
}

impl fmt::Debug for FileRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FileRef::Index(i) => write!(f, "{i}"),
            FileRef::Name(s) => f.write_str(&say(s)),
            FileRef::Other(what) => f.write_str(what),
        }
    }
}

/// One item of a batch, as asked. It should name exactly one image source; one that names none
/// or several is reported, and the rest of the batch goes on.
#[derive(Clone, Default)]
pub struct ItemIn {
    pub image_url: Option<String>,
    /// Plain base64 or a `data:` URI.
    pub image_base64: Option<String>,
    /// One of the batch's files, by index or by name.
    pub image_file: Option<FileRef>,
    pub shop_link: Option<String>,
    /// The caller's own id for the item, such as `WRD-0005`.
    pub external_id: Option<String>,
    /// The SHA-256 the image's bytes should have, as hex.
    pub sha256: Option<String>,
}

impl ItemIn {
    pub fn url(image_url: impl Into<String>, shop_link: Option<String>) -> Self {
        ItemIn {
            image_url: Some(image_url.into()),
            shop_link,
            ..ItemIn::default()
        }
    }

    pub fn base64(data: impl Into<String>, shop_link: Option<String>) -> Self {
        ItemIn {
            image_base64: Some(data.into()),
            shop_link,
            ..ItemIn::default()
        }
    }

    pub fn file(index: u32, shop_link: Option<String>) -> Self {
        ItemIn {
            image_file: Some(FileRef::Index(index.into())),
            shop_link,
            ..ItemIn::default()
        }
    }

    /// A file named by its `file_name` or `file_id`.
    pub fn file_named(name: impl Into<String>, shop_link: Option<String>) -> Self {
        ItemIn {
            image_file: Some(FileRef::Name(name.into())),
            shop_link,
            ..ItemIn::default()
        }
    }

    pub fn external_id(mut self, id: impl Into<String>) -> Self {
        self.external_id = Some(id.into());
        self
    }

    pub fn sha256(mut self, hex: impl Into<String>) -> Self {
        self.sha256 = Some(hex.into());
        self
    }
}

impl fmt::Debug for ItemIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemIn")
            .field("image_url", &self.image_url)
            .field(
                "image_base64",
                &self.image_base64.as_ref().map(|b| format!("<{} characters>", b.len())),
            )
            .field("image_file", &self.image_file)
            .field("shop_link", &self.shop_link)
            .field("external_id", &self.external_id)
            .field("sha256", &self.sha256.as_deref().map(say))
            .finish()
    }
}

/// `external_id`: 1 to 64 characters from `[A-Za-z0-9._:/-]`, starting with a letter or digit.
pub fn valid_external_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
}

pub const EXTERNAL_ID_RULE: &str =
    "external_id must be 1 to 64 characters from A-Z a-z 0-9 . _ : / -, starting with a letter or digit";

/// A SHA-256 as hex: 64 characters, either case.
pub fn valid_sha256(hex: &str) -> bool {
    hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())
}

pub const SHA256_RULE: &str =
    "sha256 must be the SHA-256 of the image's bytes, as 64 hex characters; leave it out if you do not have it";

/// What `image_file` is, for the reason given when an item names no attached file.
pub const FILE_GUIDE: &str = "image_file is the index (from 0) or file_name of a file attached in ChatGPT, as \
listed in image_files; the server cannot read files on the assistant's side. Attach the file, or send it as \
image_base64.";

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
    pub sha256: String,
}

/// Which attached file an item named: never its download URL.
#[derive(Debug, Clone, Serialize)]
pub struct FileOut {
    pub index: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemOut {
    /// Where the image came from: `url`, `base64` or `file`. Absent when the item named none or
    /// several.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    /// The image URL, for a `url` item that is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<FileOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shop_link: Option<String>,
    pub status: Status,
    /// The new piece's or wishlist item's id, when Whering gave one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageInfo>,
    /// For a duplicate: when it was saved, as what, and what matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_before: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ItemOut {
    fn new(status: Status) -> Self {
        ItemOut {
            source: None,
            image_url: None,
            file: None,
            external_id: None,
            shop_link: None,
            status,
            id: None,
            image: None,
            saved_before: None,
            reason: None,
        }
    }

    fn with(&self, status: Status) -> Self {
        ItemOut { status, ..self.clone() }
    }

    fn because(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// The result of an item that cannot be attempted.
    fn refuse(self, reason: impl Into<String>) -> Box<Self> {
        Box::new(self.because(reason))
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

/// Where one item's image comes from, once the item is known to name exactly one.
enum Source {
    Url(String),
    Base64(String),
    File(ChatFile),
}

impl Source {
    fn name(&self) -> &'static str {
        match self {
            Source::Url(_) => "url",
            Source::Base64(_) => "base64",
            Source::File(_) => "file",
        }
    }
}

/// An item that can be attempted, and how its result describes it.
struct Prepared {
    source: Source,
    shop_link: Option<String>,
    external_id: Option<String>,
    /// The hash the image's bytes must have, lowercased.
    sha256: Option<String>,
    label: ItemOut,
}

/// Check an item's fields. `Err` is its result (skipped, with the reason).
fn prepare(item: ItemIn, files: &[ChatFile], dest: Destination) -> Result<Prepared, Box<ItemOut>> {
    let ItemIn {
        image_url,
        image_base64,
        image_file,
        shop_link,
        external_id,
        sha256,
    } = item;
    let image_url = image_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    let image_base64 = image_base64.filter(|b| !b.trim().is_empty());
    let image_file = image_file.filter(|f| !matches!(f, FileRef::Name(n) if n.trim().is_empty()));
    let external_id = external_id.map(|e| e.trim().to_string()).filter(|e| !e.is_empty());
    let shop_link = shop_link.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let sha256 = sha256.map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty());
    let id_ok = external_id.as_deref().map(valid_external_id);
    let shop_ok = shop_link.as_deref().map(is_http_url);
    // Which attached file the item names, or why it names none.
    let named = image_file.as_ref().map(|f| find_file(f, files));

    // Say back only what is safe to: a URL that is one, a valid id, never base64.
    let mut label = ItemOut::new(Status::Skipped);
    label.image_url = image_url.clone().filter(|u| is_http_url(u));
    if id_ok == Some(true) {
        label.external_id = external_id.clone();
    }
    if dest != Destination::Moodboard && shop_ok == Some(true) {
        label.shop_link = shop_link.clone();
    }
    label.file = match (&image_file, &named) {
        (_, Some(Ok(i))) => {
            let f = &files[*i];
            Some(FileOut {
                index: *i as u64,
                file_id: short(&f.file_id, 128),
                file_name: f.file_name.as_deref().and_then(|n| short(n, 255)),
            })
        }
        // An index out of range is said back; a name that matches nothing is in the reason.
        (Some(FileRef::Index(i)), _) => Some(FileOut {
            index: *i,
            file_id: None,
            file_name: None,
        }),
        _ => None,
    };

    let given: Vec<&str> = [
        ("image_url", image_url.is_some()),
        ("image_base64", image_base64.is_some()),
        ("image_file", image_file.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, here)| here.then_some(name))
    .collect();
    let source = match (image_url, image_base64, image_file) {
        _ if given.is_empty() => {
            return Err(label.refuse("give the image as one of image_url, image_base64 or image_file"))
        }
        _ if given.len() > 1 => {
            return Err(label.refuse(format!(
                "give only one of image_url, image_base64 or image_file; this item has {}",
                given.join(" and ")
            )))
        }
        (Some(u), _, _) => Source::Url(u),
        (_, Some(b), _) => Source::Base64(b),
        (_, _, Some(_)) => match named {
            Some(Ok(i)) => Source::File(files[i].clone()),
            Some(Err(why)) => {
                label.source = Some("file");
                return Err(label.refuse(why));
            }
            None => unreachable!("image_file is given"),
        },
        _ => unreachable!("one source is given"),
    };
    label.source = Some(source.name());
    if let Source::Url(u) = &source {
        if u.get(..5).is_some_and(|h| h.eq_ignore_ascii_case("data:")) {
            return Err(label.refuse("a data: URI is not fetched; send it as image_base64"));
        }
    }
    if id_ok == Some(false) {
        return Err(label.refuse(EXTERNAL_ID_RULE));
    }
    if sha256.as_deref().is_some_and(|h| !valid_sha256(h)) {
        return Err(label.refuse(SHA256_RULE));
    }
    // The extension always has a shop link for wishlists (the image's link, or the page), and none
    // for moodboards. The wardrobe takes a piece without one.
    let shop_link = match (dest, shop_link, shop_ok) {
        (Destination::Moodboard, _, _) => None,
        (_, Some(s), Some(true)) => Some(s),
        (Destination::Wardrobe, None, _) => None,
        (Destination::Wardrobe, Some(_), _) => {
            return Err(label.refuse("shop_link must be the product page's http(s) URL; leave it out if there is none"))
        }
        (Destination::Wishlist, _, _) => return Err(label.refuse("needs a shop_link: the product page's http(s) URL")),
    };
    Ok(Prepared {
        source,
        shop_link,
        external_id,
        sha256,
        label,
    })
}

/// The index of the one file of `files` that `f` names. `Err` is the reason it names none, with the
/// files there are.
fn find_file(f: &FileRef, files: &[ChatFile]) -> Result<usize, String> {
    let empty_guide = if files.is_empty() {
        format!(" {FILE_GUIDE}")
    } else {
        String::new()
    };
    match f {
        FileRef::Index(i) => usize::try_from(*i)
            .ok()
            .filter(|i| *i < files.len())
            .ok_or_else(|| format!("image_file {i} is out of range: {}{empty_guide}", list_files(files))),
        FileRef::Name(name) => {
            let name = name.trim();
            let hits: Vec<usize> = files
                .iter()
                .enumerate()
                .filter(|(_, f)| f.file_name.as_deref() == Some(name) || f.file_id == name)
                .map(|(i, _)| i)
                .collect();
            match hits[..] {
                [i] => Ok(i),
                [] if looks_local(name) => Err(format!(
                    "image_file {} is a path or a local file, not a file attached in ChatGPT. {FILE_GUIDE} {}",
                    say(name),
                    list_files(files)
                )),
                [] => {
                    let digits = if name.parse::<u64>().is_ok() {
                        " (an index is given as a number, not as a string)"
                    } else {
                        ""
                    };
                    Err(format!(
                        "image_file {} matches no file_name or file_id in image_files{digits}. {}{empty_guide}",
                        say(name),
                        list_files(files)
                    ))
                }
                _ => Err(format!(
                    "image_file {} matches {} files of image_files ({}); give the index of the one meant, or \
                     its file_id. {}",
                    say(name),
                    hits.len(),
                    hits.iter().map(usize::to_string).collect::<Vec<_>>().join(", "),
                    list_files(files)
                )),
            }
        }
        FileRef::Other(what) => Err(format!("image_file is {what}. {FILE_GUIDE} {}", list_files(files))),
    }
}

/// The attached files, as a reason lists them: index and file_name (or file_id), the first ten.
fn list_files(files: &[ChatFile]) -> String {
    const SHOWN: usize = 10;
    if files.is_empty() {
        return "image_files is empty: no file is attached to this call.".into();
    }
    let mut each: Vec<String> = files
        .iter()
        .take(SHOWN)
        .enumerate()
        .map(|(i, f)| match &f.file_name {
            Some(n) => format!("{i} {}", say(n)),
            None => format!("{i} (file_id {})", say(&f.file_id)),
        })
        .collect();
    if files.len() > SHOWN {
        each.push(format!("and {} more", files.len() - SHOWN));
    }
    format!(
        "image_files has {} file{}: {}.",
        files.len(),
        if files.len() == 1 { "" } else { "s" },
        each.join(", ")
    )
}

/// A path or a reference to a file on the assistant's side (its sandbox, a local disk), which the
/// server cannot read.
fn looks_local(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    s.starts_with(['/', '~']) || s.contains(":\\") || lower.starts_with("sandbox:") || lower.starts_with("file:")
}

/// A value to quote in a reason: quoted and escaped when it is at most 100 characters, and not an
/// http(s) URL (which could be a signed one); otherwise only what it is.
fn say(s: &str) -> String {
    let n = s.chars().count();
    if is_http_url(s) {
        "(a URL)".into()
    } else if n <= 100 {
        format!("{s:?}")
    } else {
        format!("(a value of {n} characters)")
    }
}

fn is_http_url(s: &str) -> bool {
    Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// `s`, when it is short enough to say back.
fn short(s: &str, max: usize) -> Option<String> {
    (!s.is_empty() && s.chars().count() <= max).then(|| s.to_string())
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

    /// A batch with no attached files.
    pub async fn save(
        &self,
        target: Target,
        items: Vec<ItemIn>,
        dry_run: bool,
        force: bool,
    ) -> Result<BatchOut, String> {
        self.save_with_files(target, items, &[], dry_run, force).await
    }

    /// A batch whose items may name `files` by index.
    pub async fn save_with_files(
        &self,
        target: Target,
        items: Vec<ItemIn>,
        files: &[ChatFile],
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

        // Items are taken one by one, so each one's base64 is freed once it is decoded.
        for item in items {
            let out = match (prepare(item, files, dest), &stop) {
                (Err(out), _) => *out,
                (Ok(p), Some(why)) => p.label.with(Status::NotAttempted).because(why.clone()),
                (Ok(p), None) => {
                    let (out, halt) = self.one(&target, p, dry_run, force, &mut gate, started).await;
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
        item: Prepared,
        dry_run: bool,
        force: bool,
        gate: &mut Option<Instant>,
        started: Instant,
    ) -> (ItemOut, Option<String>) {
        let dest = target.destination();
        let Prepared {
            source,
            shop_link,
            external_id,
            sha256: expected,
            label,
        } = item;
        let repeat = |e: Entry, by: &str| {
            let mut out = label
                .with(Status::Duplicate)
                .because("already saved here; pass force to save it again");
            let mut before = serde_json::Map::new();
            before.insert("at".into(), serde_json::json!(e.at));
            before.insert("id".into(), serde_json::json!(e.id));
            if let Some(x) = e.external_id {
                before.insert("external_id".into(), Json::String(x));
            }
            before.insert("matched".into(), Json::String(by.into()));
            out.saved_before = Some(Json::Object(before));
            out
        };
        if !force {
            if let Some(x) = external_id.as_deref() {
                if let Some(e) = self.ledger.find_external(dest, target.key(), x) {
                    return (repeat(e, "external_id"), None);
                }
            }
            if let Source::Url(u) = &source {
                if let Some(e) = self
                    .ledger
                    .find_saved(dest, target.key(), Some(u), None, shop_link.as_deref())
                {
                    return (repeat(e, "image_url"), None);
                }
            }
        }
        let source_name = source.name();
        let (image, source_url) = match source {
            Source::Url(u) => (self.images.fetch(&u).await, Some(u)),
            // Decoding a large string is a few tens of milliseconds of work: off the async threads.
            Source::Base64(b) => (
                tokio::task::spawn_blocking(move || images::decode_base64(b))
                    .await
                    .unwrap_or(Err(ImageError::Unreadable)),
                None,
            ),
            Source::File(f) => (self.images.fetch_file(&f.download_url).await, None),
        };
        let image = match image {
            Ok(i) => i,
            Err(e) => return (label.with(Status::Skipped).because(e.to_string()), None),
        };
        let info = ImageInfo {
            width: image.width,
            height: image.height,
            content_type: image.content_type.clone(),
            bytes: image.bytes.len(),
            sha256: image.sha256.clone(),
        };
        // Before anything else, dry runs too: these are not the bytes the caller meant.
        if let Some(want) = expected.filter(|h| *h != image.sha256) {
            let why = match source_name {
                "base64" => "a base64 copy was probably altered; re-encode it or attach the file instead",
                "file" => "this is not the file that was hashed; check which file image_file names",
                _ => "the URL serves other bytes than the ones hashed",
            };
            let mut out = label.with(Status::Skipped).because(format!(
                "the bytes received don't match sha256: {want} given vs {} received; {why}",
                image.sha256
            ));
            out.image = Some(info);
            return (out, None);
        }
        if !force {
            if let Some(e) = self
                .ledger
                .find_saved(dest, target.key(), None, Some(&image.sha256), shop_link.as_deref())
            {
                let mut out = repeat(e, "sha256");
                out.image = Some(info);
                return (out, None);
            }
        }
        if dry_run {
            let mut out = label.with(Status::WouldSave);
            out.image = Some(info);
            return (out, None);
        }
        match self.wait_turn(gate, started).await {
            Ok(()) => {}
            Err(Hold::Cap(why)) => return (label.with(Status::NotAttempted).because(why.clone()), Some(why)),
            Err(Hold::Budget) => {
                let why = "this call's time budget ran out".to_string();
                return (label.with(Status::NotAttempted).because(why.clone()), Some(why));
            }
        }
        let sha = image.sha256.clone();
        let result = self.send(target, shop_link.as_deref(), image).await;
        *gate = Some(Instant::now());
        let mut entry = Entry {
            at: Utc::now(),
            action: Action::Save,
            destination: dest,
            target: target.key().map(str::to_string),
            source: Some(source_name.to_string()),
            source_url,
            file_name: label.file.as_ref().and_then(|f| f.file_name.clone()),
            external_id: external_id.clone(),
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
                let mut out = label.with(Status::Saved);
                out.id = id;
                (out, None)
            }
            Err(e) => {
                entry.error = Some(e.to_string());
                let halt = e
                    .is_link_failure()
                    .then(|| format!("the Whering link is broken ({e}); nothing more was sent"));
                (label.with(Status::Failed).because(e.to_string()), halt)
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
    async fn send(
        &self,
        target: &Target,
        shop_link: Option<&str>,
        image: Image,
    ) -> Result<Option<String>, WheringError> {
        let dest = target.destination();
        let uploaded = self
            .whering
            .upload_single_image(dest, image.bytes, &image.content_type)
            .await?;
        let created = match target {
            Target::Wardrobe => self.whering.create_piece(&uploaded, shop_link).await?,
            Target::Wishlist { folder } => {
                self.whering
                    .create_wishlist_item(folder, shop_link.unwrap_or_default(), &uploaded)
                    .await?
            }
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
                source: None,
                source_url: None,
                file_name: None,
                external_id: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_ids() {
        for ok in ["WRD-0005", "a", "x.y_z:1/2-3", &"A".repeat(64)] {
            assert!(valid_external_id(ok), "{ok}");
        }
        for bad in ["", "-WRD", ".a", "WRD 5", "WRD#5", "é1", &"A".repeat(65)] {
            assert!(!valid_external_id(bad), "{bad}");
        }
    }

    #[test]
    fn sha256s() {
        assert!(valid_sha256(&"a".repeat(64)));
        assert!(valid_sha256(&"0123456789abcdefABCDEF".repeat(3)[..64]));
        for bad in ["", "abc", &"a".repeat(63), &"a".repeat(65), &"g".repeat(64)] {
            assert!(!valid_sha256(bad), "{bad}");
        }
    }

    #[test]
    fn local_references() {
        for local in [
            "/mnt/data/x.png",
            "~/x.png",
            "C:\\Users\\x.png",
            "sandbox:/mnt/data/x.png",
            "FILE:///x.png",
        ] {
            assert!(looks_local(local), "{local}");
        }
        for name in ["x.png", "IMG 0001.jpg", "file_abc123", "photos/x.png"] {
            assert!(!looks_local(name), "{name}");
        }
    }

    #[test]
    fn file_refs_from_any_json() {
        let read = |v: Json| serde_json::from_value::<FileRef>(v).unwrap();
        assert_eq!(read(serde_json::json!(2)), FileRef::Index(2));
        assert_eq!(read(serde_json::json!("a.png")), FileRef::Name("a.png".into()));
        assert_eq!(
            read(serde_json::json!(-1)),
            FileRef::Other("-1, a negative number".into())
        );
        assert_eq!(
            read(serde_json::json!(1.5)),
            FileRef::Other("1.5, a decimal number".into())
        );
        assert_eq!(read(serde_json::json!({"a": 1})), FileRef::Other("an object".into()));
        assert_eq!(read(serde_json::json!([0])), FileRef::Other("an array".into()));
        assert_eq!(read(serde_json::json!(true)), FileRef::Other("true, a boolean".into()));
    }

    #[test]
    fn debug_never_prints_base64_or_a_signed_url() {
        let item = ItemIn::base64("iVBORw0KGgoAAAANSUhEUgAAAZAAAAIVCAYAAAA", None);
        assert!(!format!("{item:?}").contains("iVBOR"));
        let long = "iVBORw0KGgoAAAANSUhEUgAAAZAAAAIVCAYAAAA".repeat(4);
        let item = ItemIn::file_named(long.clone(), None).sha256(long);
        assert!(!format!("{item:?}").contains("iVBOR"), "{item:?}");
        let f = ChatFile {
            download_url: "https://files.example/x?sig=secret".into(),
            file_id: "file_1".into(),
            mime_type: None,
            file_name: Some("a.jpg".into()),
        };
        assert!(!format!("{f:?}").contains("secret"));
    }
}
