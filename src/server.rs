//! The MCP tools.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, MetaObject, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value as Json};

use crate::extension::{self, LIST_PAGE_SIZE};
use crate::ledger::{Action, Entry};
use crate::product::PageReader;
use crate::saver::{valid_external_id, ChatFile, FileRef, ItemIn, Saver, Target, EXTERNAL_ID_RULE};
use crate::whering::{Page, WheringError, WARDROBE_PAGE_SIZE};

const INSTRUCTIONS: &str = "This server saves clothes to the user's Whering account the way Whering's own \
browser extension does: an image, and the product page it came from when there is one, to the wardrobe, a \
wishlist folder or a moodboard. Whering removes the background and classifies each piece itself; there is no \
brand, price or category to send. Give each item's image as exactly one of: `image_url` (use \
`find_product_images` to get candidates from a product page; many retailers block it, so pass image URLs you \
found yourself); `image_file`, a file the user attached in ChatGPT, named by its index in `image_files` (from 0) \
or its file_name: it is not a path, and the server cannot read files on your side (such as /mnt/data/...); or \
`image_base64`, for small images only (do not try to write out a photo as base64 in a chat). With image_base64, \
compute the file's SHA-256 before encoding it and pass it as the item's `sha256`: the server checks the bytes it \
decodes against it, so a copy altered on the way is refused instead of saved. Up to 10 items per call. Give `external_id` when the user has their own id for a piece (such as WRD-0005): it is recorded and \
stops a second save of the same id. Saves go at a person's pace, several seconds apart, with hourly and daily \
caps; when a call runs out of time or hits a cap, unattempted items are reported, and sending the same batch \
again skips what was saved. Prefer the product's main photo, of the item alone, at the largest size offered. \
Saves cannot be undone here (the extension cannot either): confirm the list with the user before saving many \
items, and use `dry_run` to check images first. New wardrobe pieces are public by default. `list_wardrobe` and \
`get_wardrobe_piece` read the wardrobe, marking the pieces this server saved; `find_saved` looks up past saves \
by external_id or image hash. This server cannot edit or delete pieces; the user does that in the Whering app.";

/// The most list pages read for one list call (10 per page, as the extension asks).
const MAX_LIST_PAGES: u32 = 20;

/// The most keys one `find_saved` call looks up, of each kind.
const MAX_LOOKUPS: usize = 100;

pub struct App {
    pub saver: Saver,
    pub pages: PageReader,
}

#[derive(Clone)]
pub struct WardrobeServer {
    app: Arc<App>,
    tool_router: ToolRouter<WardrobeServer>,
}

/// Tool arguments. serde's message for a mistyped value quotes the value, and that value could be
/// an image's base64 put in the wrong field; this keeps the message but drops long quotes from it.
pub struct Args<T>(pub T);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Args<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Json::deserialize(d)?;
        serde_json::from_value(v)
            .map(Args)
            .map_err(|e| serde::de::Error::custom(scrub(&e.to_string())))
    }
}

impl<T: JsonSchema> JsonSchema for Args<T> {
    fn inline_schema() -> bool {
        T::inline_schema()
    }
    fn schema_name() -> Cow<'static, str> {
        T::schema_name()
    }
    fn schema_id() -> Cow<'static, str> {
        T::schema_id()
    }
    fn json_schema(g: &mut SchemaGenerator) -> Schema {
        T::json_schema(g)
    }
}

/// An error message without quoted values over 32 characters or runs of 40 non-spaces.
fn scrub(msg: &str) -> String {
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""(?:[^"\\]|\\.){33,}"|`[^`]{33,}`"#).expect("static regex"));
    static RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\S{40,}").expect("static regex"));
    let m = QUOTED.replace_all(msg, "(a long value)");
    RUN.replace_all(&m, "(a long value)").into_owned()
}

/// The file object ChatGPT passes for each attached file, with the four properties its tool scan
/// requires (`download_url` and `file_id` required, the others declared).
impl JsonSchema for ChatFile {
    fn schema_name() -> Cow<'static, str> {
        "OpenAIFile".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "object",
            "description": "A file the user attached, as ChatGPT passes it.",
            "properties": {
                "download_url": {"type": "string", "description": "A temporary URL to download the file from."},
                "file_id": {"type": "string"},
                "mime_type": {"type": "string"},
                "file_name": {"type": "string"},
            },
            "required": ["download_url", "file_id"],
        })
    }
}

/// `image_file`: an index or a name, in one plain type list. Inlined, so the field's `Option` adds
/// `null` to the list and its description sits beside it. Other values are read too, and refused
/// per item (`FileRef::Other`), but the schema offers only these two.
impl JsonSchema for FileRef {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        "FileRef".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({"type": ["integer", "string"], "minimum": 0})
    }
}

/// `_meta` for a tool whose `image_files` ChatGPT fills with the user's attached files.
fn file_params() -> MetaObject {
    let mut m = MetaObject::new();
    m.0.insert("openai/fileParams".into(), json!(["image_files"]));
    m
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PageParams {
    /// The product page's URL.
    pub url: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct WardrobeItem {
    /// The image's URL (http or https), such as the product photo. Give exactly one of image_url,
    /// image_base64 or image_file.
    #[serde(default)]
    pub image_url: Option<String>,
    /// The image itself, as base64 or a `data:image/...;base64,` URI: JPEG, PNG or WebP, at most 15 MB.
    /// For small images and scripts; a photo the user attached goes through image_file. Compute the
    /// file's sha256 before encoding it and pass it too, so a copy altered on the way is caught.
    #[serde(default)]
    pub image_base64: Option<String>,
    /// Which of image_files (the files the user attached in ChatGPT) holds the image: its index, from 0,
    /// or its file_name or file_id. Not a path: the server cannot read files on the assistant's side
    /// (such as /mnt/data/...); send such an image as image_base64.
    #[serde(default)]
    pub image_file: Option<FileRef>,
    /// The SHA-256 of the image's bytes, as 64 hex characters, when you have it. The server checks the
    /// bytes it decodes or downloads against it and saves nothing if they differ. Recommended with
    /// image_base64: compute it from the file before encoding.
    #[serde(default)]
    pub sha256: Option<String>,
    /// The product page the image is from, kept as the piece's shop link. Leave it out when there is none.
    #[serde(default)]
    pub shop_link: Option<String>,
    /// The user's own id for this piece, such as WRD-0005: 1 to 64 of A-Z a-z 0-9 . _ : / -, starting with a
    /// letter or digit. It is recorded, and an id already saved to the wardrobe makes the item a duplicate.
    #[serde(default)]
    pub external_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WishlistItem {
    /// The image's URL (http or https), such as the product photo. Give exactly one of image_url,
    /// image_base64 or image_file.
    #[serde(default)]
    pub image_url: Option<String>,
    /// The image itself, as base64 or a `data:image/...;base64,` URI: JPEG, PNG or WebP, at most 15 MB.
    /// For small images and scripts; a photo the user attached goes through image_file. Compute the
    /// file's sha256 before encoding it and pass it too, so a copy altered on the way is caught.
    #[serde(default)]
    pub image_base64: Option<String>,
    /// Which of image_files (the files the user attached in ChatGPT) holds the image: its index, from 0,
    /// or its file_name or file_id. Not a path: the server cannot read files on the assistant's side
    /// (such as /mnt/data/...); send such an image as image_base64.
    #[serde(default)]
    pub image_file: Option<FileRef>,
    /// The SHA-256 of the image's bytes, as 64 hex characters, when you have it. The server checks the
    /// bytes it decodes or downloads against it and saves nothing if they differ. Recommended with
    /// image_base64: compute it from the file before encoding.
    #[serde(default)]
    pub sha256: Option<String>,
    /// The product page the image is from. Whering keeps it as the wishlist item's link.
    pub shop_link: String,
    /// The user's own id for this item: 1 to 64 of A-Z a-z 0-9 . _ : / -, starting with a letter or digit.
    /// An id already saved to this folder makes the item a duplicate.
    #[serde(default)]
    pub external_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MoodboardItem {
    /// The image's URL (http or https). Give exactly one of image_url, image_base64 or image_file.
    #[serde(default)]
    pub image_url: Option<String>,
    /// The image itself, as base64 or a `data:image/...;base64,` URI: JPEG, PNG or WebP, at most 15 MB.
    /// Compute the file's sha256 before encoding it and pass it too, so a copy altered on the way is caught.
    #[serde(default)]
    pub image_base64: Option<String>,
    /// Which of image_files (the files the user attached in ChatGPT) holds the image: its index, from 0,
    /// or its file_name or file_id. Not a path: the server cannot read files on the assistant's side
    /// (such as /mnt/data/...); send such an image as image_base64.
    #[serde(default)]
    pub image_file: Option<FileRef>,
    /// The SHA-256 of the image's bytes, as 64 hex characters, when you have it. The server checks the
    /// bytes it decodes or downloads against it and saves nothing if they differ. Recommended with
    /// image_base64: compute it from the file before encoding.
    #[serde(default)]
    pub sha256: Option<String>,
    /// The user's own id for this image. An id already added to this moodboard makes it a duplicate.
    #[serde(default)]
    pub external_id: Option<String>,
}

impl From<WardrobeItem> for ItemIn {
    fn from(i: WardrobeItem) -> Self {
        ItemIn {
            image_url: i.image_url,
            image_base64: i.image_base64,
            image_file: i.image_file,
            shop_link: i.shop_link,
            external_id: i.external_id,
            sha256: i.sha256,
        }
    }
}

impl From<WishlistItem> for ItemIn {
    fn from(i: WishlistItem) -> Self {
        ItemIn {
            image_url: i.image_url,
            image_base64: i.image_base64,
            image_file: i.image_file,
            shop_link: Some(i.shop_link),
            external_id: i.external_id,
            sha256: i.sha256,
        }
    }
}

impl From<MoodboardItem> for ItemIn {
    fn from(i: MoodboardItem) -> Self {
        ItemIn {
            image_url: i.image_url,
            image_base64: i.image_base64,
            image_file: i.image_file,
            shop_link: None,
            external_id: i.external_id,
            sha256: i.sha256,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct SaveToWardrobeParams {
    /// Up to 10 items, each one image (by URL, attached file or base64) and its product page when there is one.
    pub items: Vec<WardrobeItem>,
    /// The files the user attached in ChatGPT, which ChatGPT fills in; items name one (image_file) by its index
    /// or file_name.
    #[serde(default)]
    pub image_files: Vec<ChatFile>,
    /// Get and check the images and report what would be saved, without saving anything.
    #[serde(default)]
    pub dry_run: bool,
    /// Save even images (or external ids) this server has already saved here.
    #[serde(default)]
    pub force: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct SaveToWishlistParams {
    /// The wishlist folder's name, as `list_wishlist_folders` shows it.
    pub folder: String,
    /// Up to 10 items, each one image (by URL, attached file or base64) and its product page.
    pub items: Vec<WishlistItem>,
    /// The files the user attached in ChatGPT, which ChatGPT fills in; items name one (image_file) by its index
    /// or file_name.
    #[serde(default)]
    pub image_files: Vec<ChatFile>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct AddToMoodboardParams {
    /// The moodboard's id, from `list_moodboards` or `create_moodboard`.
    pub moodboard_id: String,
    /// Up to 10 items, each one image by URL, attached file or base64.
    #[serde(default)]
    pub items: Vec<MoodboardItem>,
    /// The older form: image URLs alone. Counted with items.
    #[serde(default)]
    pub image_urls: Vec<String>,
    /// The files the user attached in ChatGPT, which ChatGPT fills in; items name one (image_file) by its index
    /// or file_name.
    #[serde(default)]
    pub image_files: Vec<ChatFile>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NameParams {
    /// The name, 1 to 100 characters.
    pub name: String,
}

/// The wardrobe orders Whering's web app offers.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
pub enum WardrobeSort {
    #[default]
    #[serde(rename = "createdAt-desc")]
    CreatedAtDesc,
    #[serde(rename = "createdAt-asc")]
    CreatedAtAsc,
    #[serde(rename = "wornCount-desc")]
    WornCountDesc,
    #[serde(rename = "wornCount-asc")]
    WornCountAsc,
    #[serde(rename = "costPerWear-desc")]
    CostPerWearDesc,
    #[serde(rename = "costPerWear-asc")]
    CostPerWearAsc,
}

impl WardrobeSort {
    fn as_str(self) -> &'static str {
        match self {
            WardrobeSort::CreatedAtDesc => "createdAt-desc",
            WardrobeSort::CreatedAtAsc => "createdAt-asc",
            WardrobeSort::WornCountDesc => "wornCount-desc",
            WardrobeSort::WornCountAsc => "wornCount-asc",
            WardrobeSort::CostPerWearDesc => "costPerWear-desc",
            WardrobeSort::CostPerWearAsc => "costPerWear-asc",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListWardrobeParams {
    /// The page, from 0. A page holds 12 pieces, as in Whering's web app.
    #[serde(default)]
    pub page: u32,
    /// The order. Newest first by default.
    #[serde(default)]
    pub sort: WardrobeSort,
    /// Text to search for, at most 100 characters.
    #[serde(default)]
    pub search: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PieceParams {
    /// The piece's id, from `list_wardrobe` or a save's result.
    pub id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindSavedParams {
    /// Up to 100 external ids (such as WRD-0005) to look up.
    #[serde(default)]
    pub external_ids: Vec<String>,
    /// Up to 100 image hashes (SHA-256, 64 hex characters, as a save's result gives them) to look up.
    #[serde(default)]
    pub sha256s: Vec<String>,
}

fn ok(v: Json) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::structured(v))
}

fn fail(msg: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(msg.into())]))
}

/// A Whering timestamp as ISO 8601. Numbers above 1e12 are milliseconds, others seconds; a
/// Firestore-style `{_seconds}` and an ISO string are taken too. Anything else is null.
fn iso_time(v: &Json) -> Json {
    fn from_number(x: f64) -> Option<DateTime<Utc>> {
        let ms = if x.abs() > 1e12 { x } else { x * 1000.0 };
        DateTime::from_timestamp_millis(ms as i64)
    }
    let at = match v {
        Json::Number(n) => n.as_f64().and_then(from_number),
        Json::String(s) => match s.trim().parse::<f64>() {
            Ok(x) => from_number(x),
            Err(_) => DateTime::parse_from_rfc3339(s.trim())
                .ok()
                .map(|t| t.with_timezone(&Utc)),
        },
        Json::Object(o) => o
            .get("_seconds")
            .or_else(|| o.get("seconds"))
            .and_then(Json::as_f64)
            .and_then(|s| DateTime::from_timestamp_millis((s * 1000.0) as i64)),
        _ => None,
    };
    at.map_or(Json::Null, |t| {
        Json::String(t.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    })
}

/// A name: the string itself, or an object's `name` (or `label`, `title`).
fn name_of(v: &Json) -> Option<String> {
    match v {
        Json::String(s) if !s.is_empty() => Some(s.clone()),
        Json::Object(o) => ["name", "label", "title"]
            .iter()
            .find_map(|k| o.get(*k).and_then(Json::as_str).filter(|s| !s.is_empty()))
            .map(str::to_string),
        _ => None,
    }
}

fn colour_names(v: &Json) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(name_of).collect())
        .unwrap_or_default()
}

fn id_of(v: &Json) -> Option<String> {
    match v {
        Json::String(s) if !s.is_empty() => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// What a ledger entry says about a piece this server saved.
fn saved_by_us(e: &Entry) -> Json {
    json!({"external_id": e.external_id, "saved_at": e.at, "sha256": e.sha256})
}

/// A save, as `find_saved` reports it.
fn save_record(e: &Entry) -> Json {
    let mut r = serde_json::Map::new();
    r.insert("destination".into(), json!(e.destination));
    r.insert("target".into(), json!(e.target));
    r.insert("id".into(), json!(e.id));
    r.insert("saved_at".into(), json!(e.at));
    if let Some(x) = &e.external_id {
        r.insert("external_id".into(), json!(x));
    }
    if let Some(s) = &e.sha256 {
        r.insert("sha256".into(), json!(s));
    }
    Json::Object(r)
}

fn valid_piece_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl WardrobeServer {
    pub fn new(app: Arc<App>) -> Self {
        WardrobeServer {
            app,
            tool_router: Self::tools(),
        }
    }

    fn whering_failure(&self, e: &WheringError) -> Result<CallToolResult, ErrorData> {
        if e.is_link_failure() {
            self.app.saver.metrics.link(false);
        }
        fail(e.to_string())
    }

    async fn all_pages(&self, moodboards: bool) -> Result<Vec<Json>, WheringError> {
        let mut out = Vec::new();
        for page in 0..MAX_LIST_PAGES {
            let w = &self.app.saver.whering;
            let Page { items, end } = if moodboards {
                w.get_moodboards(page, LIST_PAGE_SIZE).await?
            } else {
                w.get_wishlist_folders(page, LIST_PAGE_SIZE).await?
            };
            let empty = items.is_empty();
            out.extend(items);
            if end || empty {
                break;
            }
        }
        Ok(out)
    }

    async fn run_batch(
        &self,
        target: Target,
        items: Vec<ItemIn>,
        files: Vec<ChatFile>,
        dry_run: bool,
        force: bool,
    ) -> Result<CallToolResult, ErrorData> {
        match self
            .app
            .saver
            .save_with_files(target, items, &files, dry_run, force)
            .await
        {
            Ok(out) => ok(serde_json::to_value(out).unwrap_or_default()),
            Err(e) => fail(e),
        }
    }

    /// A wardrobe piece as `list_wardrobe` shows it, marked when this server saved it.
    fn piece_summary(&self, p: &Json) -> serde_json::Map<String, Json> {
        let id = id_of(&p["id"]);
        let image = ["nobg_image_url", "cropped_image_url", "image_url"]
            .iter()
            .find_map(|k| p[*k].as_str().filter(|s| !s.is_empty()));
        let mut out = serde_json::Map::new();
        out.insert("id".into(), json!(id));
        out.insert("category".into(), p["tax"].clone());
        out.insert("image".into(), json!(image));
        out.insert("created_at".into(), iso_time(&p["created_at"]));
        out.insert("archived".into(), p["archived"].clone());
        out.insert("brand".into(), json!(name_of(&p["brand"])));
        out.insert("shop_link".into(), p["shop_link"].clone());
        out.insert("colours".into(), json!(colour_names(&p["colours"])));
        out.insert("is_favorite".into(), p["is_favorite"].clone());
        out.insert("privacy".into(), p["privacy"].clone());
        if let Some(e) = id.as_deref().and_then(|id| self.app.saver.ledger.find_piece(id)) {
            out.insert("saved_by_us".into(), saved_by_us(&e));
        }
        out
    }
}

#[tool_router(router = tools, vis = "pub")]
impl WardrobeServer {
    /// Whether the Whering link works, whose account it is, and how many saves the hourly and daily caps leave.
    #[tool(annotations(title = "Whering status", read_only_hint = true, open_world_hint = true))]
    async fn whering_status(&self) -> Result<CallToolResult, ErrorData> {
        let s = &self.app.saver;
        let (hour, day) = s.usage();
        let caps = json!({
            "last_hour": hour, "per_hour": s.limits.per_hour,
            "last_24_hours": day, "per_day": s.limits.per_day,
            "seconds_between_saves": s.limits.min_gap.as_secs_f64(),
            "items_per_call": s.limits.per_call,
        });
        let profile = match s.whering.uid().await {
            Ok(uid) => s.whering.user_by_id(&uid).await,
            Err(e) => Err(e),
        };
        match profile {
            Ok(p) => {
                s.metrics.link(true);
                ok(json!({
                    "linked": true,
                    "first_name": p["first_name"],
                    "saves": caps,
                    "matches_extension_version": extension::pinned_version(),
                }))
            }
            Err(e) => {
                if e.is_link_failure() {
                    s.metrics.link(false);
                }
                ok(json!({
                    "linked": false,
                    "problem": e.to_string(),
                    "saves": caps,
                    "matches_extension_version": extension::pinned_version(),
                }))
            }
        }
    }

    /// Candidate product images on a product page (social and structured-data images first, then large
    /// `<img>`s), and the shop link to save them with. Many retailers refuse a server's request; then
    /// `blocked` says so and you should pass image URLs you found yourself. Makes no Whering call.
    #[tool(annotations(title = "Find product images", read_only_hint = true, open_world_hint = true))]
    async fn find_product_images(
        &self,
        Parameters(Args(p)): Parameters<Args<PageParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        match self.app.pages.read(&p.url).await {
            Ok(page) => ok(serde_json::to_value(page).unwrap_or_default()),
            Err(e) => fail(e),
        }
    }

    /// Save clothes to the Whering wardrobe, as the extension's "Add to wardrobe": up to 10 items, each one
    /// image as image_url, image_file or image_base64, with its product page when there is one. image_file is
    /// the index or file_name of a file the user attached in ChatGPT (image_files), never a path: the server
    /// cannot read files on the assistant's side. With image_base64, pass the sha256 of the file computed
    /// before encoding, so an altered copy is refused. Each image must be over 200 px on its shorter side;
    /// attached and base64 images must be JPEG, PNG or WebP. Returns one result per item: saved (with the
    /// piece id), duplicate, skipped (with the reason), failed, or not_attempted.
    #[tool(
        meta = file_params(),
        annotations(
            title = "Save to wardrobe",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn save_to_wardrobe(
        &self,
        Parameters(Args(p)): Parameters<Args<SaveToWardrobeParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let items = p.items.into_iter().map(ItemIn::from).collect();
        self.run_batch(Target::Wardrobe, items, p.image_files, p.dry_run, p.force)
            .await
    }

    /// The user's Whering wishlist folders.
    #[tool(annotations(title = "List wishlist folders", read_only_hint = true, open_world_hint = true))]
    async fn list_wishlist_folders(&self) -> Result<CallToolResult, ErrorData> {
        match self.all_pages(false).await {
            Ok(folders) => {
                let folders: Vec<Json> = folders.iter().map(|f| json!({"name": f["name"]})).collect();
                ok(json!({ "folders": folders }))
            }
            Err(e) => self.whering_failure(&e),
        }
    }

    /// Create a Whering wishlist folder, as the extension's "New wishlist".
    #[tool(annotations(
        title = "Create wishlist folder",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = false,
        open_world_hint = true
    ))]
    async fn create_wishlist_folder(
        &self,
        Parameters(Args(p)): Parameters<Args<NameParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        match self.app.saver.create(Action::CreateFolder, &p.name).await {
            Ok(_) => ok(json!({"created": {"name": p.name.trim()}})),
            Err(e) => fail(e),
        }
    }

    /// Save clothes to a Whering wishlist folder, as the extension's wishlist "Add": up to 10 items, each one
    /// image (image_url, image_file or image_base64) and its product page. image_file is the index or
    /// file_name of a file the user attached in ChatGPT (image_files), never a path. With image_base64, pass
    /// the sha256 of the file computed before encoding, so an altered copy is refused.
    #[tool(
        meta = file_params(),
        annotations(
            title = "Save to wishlist",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn save_to_wishlist(
        &self,
        Parameters(Args(p)): Parameters<Args<SaveToWishlistParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let folder = p.folder.trim().to_string();
        if folder.is_empty() {
            return fail("name the wishlist folder (list_wishlist_folders shows them)");
        }
        let items = p.items.into_iter().map(ItemIn::from).collect();
        self.run_batch(Target::Wishlist { folder }, items, p.image_files, p.dry_run, p.force)
            .await
    }

    /// The user's Whering moodboards, with their ids.
    #[tool(annotations(title = "List moodboards", read_only_hint = true, open_world_hint = true))]
    async fn list_moodboards(&self) -> Result<CallToolResult, ErrorData> {
        match self.all_pages(true).await {
            Ok(boards) => {
                let boards: Vec<Json> = boards
                    .iter()
                    .map(|b| json!({"id": b["id"], "name": b["name"]}))
                    .collect();
                ok(json!({ "moodboards": boards }))
            }
            Err(e) => self.whering_failure(&e),
        }
    }

    /// Create a Whering moodboard, as the extension's "New moodboard". Returns its id.
    #[tool(annotations(
        title = "Create moodboard",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = false,
        open_world_hint = true
    ))]
    async fn create_moodboard(
        &self,
        Parameters(Args(p)): Parameters<Args<NameParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        match self.app.saver.create(Action::CreateMoodboard, &p.name).await {
            Ok(b) => ok(json!({"created": {"id": b["id"], "name": b["name"]}})),
            Err(e) => fail(e),
        }
    }

    /// Add images to a Whering moodboard, as the extension's moodboard "Add": up to 10 items, each one image
    /// as image_url, image_file or image_base64. image_file is the index or file_name of a file the user
    /// attached in ChatGPT (image_files), never a path. With image_base64, pass the sha256 of the file
    /// computed before encoding, so an altered copy is refused.
    #[tool(
        meta = file_params(),
        annotations(
            title = "Add to moodboard",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn add_to_moodboard(
        &self,
        Parameters(Args(p)): Parameters<Args<AddToMoodboardParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = p.moodboard_id.trim().to_string();
        let items = p
            .image_urls
            .into_iter()
            .map(|u| ItemIn::url(u, None))
            .chain(p.items.into_iter().map(ItemIn::from))
            .collect();
        self.run_batch(Target::Moodboard { id }, items, p.image_files, p.dry_run, p.force)
            .await
    }

    /// One page (12 pieces) of the user's Whering wardrobe, as Whering's web app lists it: each piece's id,
    /// category, image, when it was added, brand, shop link, colours and more. A piece this server saved
    /// carries `saved_by_us` (its external_id, when, and the image's sha256); one added another way has none.
    #[tool(annotations(title = "List wardrobe", read_only_hint = true, open_world_hint = true))]
    async fn list_wardrobe(
        &self,
        Parameters(Args(p)): Parameters<Args<ListWardrobeParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let search = p.search.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if search.is_some_and(|s| s.chars().count() > 100) {
            return fail("search is at most 100 characters");
        }
        let body = match self
            .app
            .saver
            .whering
            .list_pieces(p.page, p.sort.as_str(), search)
            .await
        {
            Ok(b) => b,
            Err(e) => return self.whering_failure(&e),
        };
        let pieces: Vec<Json> = body["pieces"]
            .as_array()
            .map(|a| a.iter().map(|x| Json::Object(self.piece_summary(x))).collect())
            .unwrap_or_default();
        let end = body["end"]
            .as_bool()
            .unwrap_or(pieces.len() < WARDROBE_PAGE_SIZE as usize);
        ok(json!({
            "page": if body["page"].is_null() { json!(p.page) } else { body["page"].clone() },
            "end": end,
            "total": body["total"],
            "archived_total": body["archived_total"],
            "unarchived_total": body["unarchived_total"],
            "pieces": pieces,
        }))
    }

    /// One piece of the user's Whering wardrobe, by id: what `list_wardrobe` shows, with its size, season,
    /// times worn, price, care details and comments.
    #[tool(annotations(title = "Get wardrobe piece", read_only_hint = true, open_world_hint = true))]
    async fn get_wardrobe_piece(
        &self,
        Parameters(Args(p)): Parameters<Args<PieceParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = p.id.trim();
        if !valid_piece_id(id) {
            return fail("that is not a piece id: 1 to 64 of A-Z a-z 0-9 _ - (list_wardrobe shows them)");
        }
        let body = match self.app.saver.whering.get_piece(id).await {
            Ok(b) => b,
            Err(e) => return self.whering_failure(&e),
        };
        // The piece itself, or wrapped as {piece}.
        let piece = if body.get("id").is_none() && body["piece"].is_object() {
            &body["piece"]
        } else {
            &body
        };
        let mut out = self.piece_summary(piece);
        let saved = out.remove("saved_by_us");
        for k in ["size", "season", "worn_count", "price", "care_details", "comments"] {
            out.insert(k.into(), piece[k].clone());
        }
        if let Some(s) = saved {
            out.insert("saved_by_us".into(), s);
        }
        ok(Json::Object(out))
    }

    /// Look up past saves in this server's own record, by external_id and by image sha256 (up to 100 of
    /// each). For each key: where it was saved (destination, folder or moodboard), the piece id and when; or
    /// found: false. Makes no Whering call.
    #[tool(annotations(title = "Find saved", read_only_hint = true, open_world_hint = true))]
    async fn find_saved(
        &self,
        Parameters(Args(p)): Parameters<Args<FindSavedParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        if p.external_ids.is_empty() && p.sha256s.is_empty() {
            return fail("give external_ids, sha256s or both");
        }
        if p.external_ids.len() > MAX_LOOKUPS || p.sha256s.len() > MAX_LOOKUPS {
            return fail(format!(
                "at most {MAX_LOOKUPS} external_ids and {MAX_LOOKUPS} sha256s per call"
            ));
        }
        let mut ids = Vec::new();
        for (i, x) in p.external_ids.iter().enumerate() {
            let x = x.trim();
            if !valid_external_id(x) {
                return fail(format!("external_ids[{i}]: {EXTERNAL_ID_RULE}"));
            }
            ids.push(x.to_string());
        }
        let mut shas = Vec::new();
        for (i, s) in p.sha256s.iter().enumerate() {
            let s = s.trim().to_ascii_lowercase();
            if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
                return fail(format!("sha256s[{i}] is not a SHA-256 (64 hex characters)"));
            }
            shas.push(s);
        }
        let saves = self.app.saver.ledger.saves();
        let found = |hit: &dyn Fn(&Entry) -> bool| -> Vec<Json> {
            saves.iter().rev().filter(|e| hit(e)).map(save_record).collect()
        };
        let by_id: Vec<Json> = ids
            .iter()
            .map(|x| {
                let s = found(&|e| e.external_id.as_deref() == Some(x));
                json!({"external_id": x, "found": !s.is_empty(), "saves": s})
            })
            .collect();
        let by_sha: Vec<Json> = shas
            .iter()
            .map(|h| {
                let s = found(&|e| e.sha256.as_deref() == Some(h));
                json!({"sha256": h, "found": !s.is_empty(), "saves": s})
            })
            .collect();
        ok(json!({"external_ids": by_id, "sha256s": by_sha}))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WardrobeServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("wardrobe-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_in_seconds_or_milliseconds() {
        let iso = |v: Json| iso_time(&v);
        assert_eq!(iso(json!(1767052800)), json!("2025-12-30T00:00:00Z"));
        assert_eq!(iso(json!(1767052800123u64)), json!("2025-12-30T00:00:00.123Z"));
        assert_eq!(iso(json!(1767052800.5)), json!("2025-12-30T00:00:00.500Z"));
        assert_eq!(
            iso(json!({"_seconds": 1767052800, "_nanoseconds": 0})),
            json!("2025-12-30T00:00:00Z")
        );
        assert_eq!(iso(json!("2025-12-30T01:00:00+01:00")), json!("2025-12-30T00:00:00Z"));
        assert_eq!(iso(json!("1767052800000")), json!("2025-12-30T00:00:00Z"));
        assert_eq!(iso(json!(null)), Json::Null);
        assert_eq!(iso(json!("soon")), Json::Null);
    }

    #[test]
    fn names_and_colours() {
        assert_eq!(
            colour_names(&json!(["white", {"name": "Navy", "hex": "#000080"}, 3, ""])),
            vec!["white", "Navy"]
        );
        assert_eq!(colour_names(&json!(null)), Vec::<String>::new());
        assert_eq!(name_of(&json!({"label": "Uniqlo"})).as_deref(), Some("Uniqlo"));
        assert_eq!(name_of(&json!(null)), None);
    }

    #[test]
    fn scrubbed_errors_keep_their_meaning() {
        let payload = "iVBORw0KGgoAAAANSUhEUgAAAZAAAAIVCAYAAAA".repeat(5);
        let err = serde_json::from_value::<Args<FindSavedParams>>(json!({"external_ids": payload}))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("invalid type"), "{err}");
        assert!(!err.contains("iVBORw0KGgoAAAANSUhEUg"), "{err}");
        assert_eq!(scrub("missing field `items`"), "missing field `items`");
    }
}
