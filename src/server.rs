//! The MCP tools.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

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

use crate::extension::Destination;
use crate::extension::{self, LIST_PAGE_SIZE};
use crate::ledger::{Action, Entry};
use crate::overlay::{self, valid_piece_id, FieldsIn, Filter, Outfit, OutfitIn, Overlay};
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
by external_id or image hash. `update_wardrobe_items` adds and removes Whering's own tags on pieces (the Tags the \
Whering app shows, `tags` on each piece): prefer Whering's tag names (`get_wardrobe_taxonomy`, whering.tags) such \
as collar, round-neck or long-sleeve, use dry_run first, and confirm with the user before removing tags from many pieces. \
Whering's other fields (styles, category, colours, fabrics, privacy) cannot be edited or pieces deleted here; the \
user does that in the Whering app. This server also keeps its own metadata for each piece, which it never sends to \
Whering: `set_piece_metadata` stores a name, category, brand, colours, materials, tags, \
attributes (garment details by key: collar, neckline, sleeve_length, pattern and so on), style tags, seasons, \
occasions, fit and styling notes (by piece id or by the external_id it was saved with). Whering's own tags \
(`tags` and `fabrics` on each piece) are often thin, so describe what the photo shows. `get_wardrobe_piece` and \
`list_wardrobe` show the metadata, and `list_wardrobe` filters by it and by Whering's own fields: tags, colours, \
category, attributes (a key set to * matches any value), and missing_attributes (such as collar) or has_metadata: false to find what \
is left to describe. `get_wardrobe_taxonomy` lists the values in use, Whering's and this server's, and the \
suggested attribute keys: reuse them so pieces filter alike. `create_outfit` keeps an outfit of \
pieces, also on this server only (it does not appear in the Whering app); `list_outfits` and `delete_outfit` \
manage them.";

/// The most list pages read for one list call (10 per page, as the extension asks).
const MAX_LIST_PAGES: u32 = 20;

/// The most keys one `find_saved` call looks up, of each kind.
const MAX_LOOKUPS: usize = 100;

/// The most wardrobe pages (12 pieces each) read for a list filtered by metadata.
const MAX_WARDROBE_PAGES: u32 = 50;

/// How long a whole-wardrobe read serves filtered lists before Whering is asked again.
const WARDROBE_FRESH: Duration = Duration::from_secs(30);

/// The most pieces one `set_piece_metadata` call changes.
const MAX_METADATA_ITEMS: usize = 50;

/// The most pieces one `update_wardrobe_items` call changes.
const MAX_TAG_EDITS: usize = 25;

/// The most tags one item adds, and the most it removes.
const MAX_TAGS_PER_EDIT: usize = 20;

/// The most tags a piece keeps after an edit.
const MAX_PIECE_TAGS: usize = 40;

/// The longest tag, in characters.
const MAX_TAG_CHARS: usize = 50;

/// The least time between two pieces' edits, across every call: a person's pace in the app.
const EDIT_GAP: Duration = Duration::from_secs(1);

/// How long one `update_wardrobe_items` call keeps going; pieces left are reported as not attempted.
const EDIT_BUDGET: Duration = Duration::from_secs(40);

/// Room left in the budget for one piece (a read and an edit).
const EDIT_ROOM: Duration = Duration::from_secs(5);

pub struct App {
    pub saver: Saver,
    pub pages: PageReader,
    pub overlay: Overlay,
    pub wardrobe: WardrobeCache,
    pub edits: EditGate,
}

/// When the last tag edit went out. Held for a whole `update_wardrobe_items` call, so calls take turns.
#[derive(Default)]
pub struct EditGate(tokio::sync::Mutex<Option<Instant>>);

/// The whole wardrobe as Whering last listed it, for lists filtered by metadata: read again after
/// [`WARDROBE_FRESH`], or after a wardrobe save.
#[derive(Default)]
pub struct WardrobeCache(Mutex<Option<Listed>>);

#[derive(Clone)]
struct Listed {
    at: Instant,
    sort: &'static str,
    search: Option<String>,
    pieces: Arc<Vec<Json>>,
    /// The first page's answer without its pieces: the totals.
    head: Arc<Json>,
    truncated: bool,
}

impl WardrobeCache {
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn fresh(&self, sort: &str, search: Option<&str>) -> Option<Listed> {
        let g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        g.as_ref()
            .filter(|l| l.at.elapsed() < WARDROBE_FRESH && l.sort == sort && l.search.as_deref() == search)
            .cloned()
    }

    fn put(&self, l: Listed) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(l);
    }

    /// Whether the last read held this piece, however old it is.
    fn holds(&self, id: &str) -> bool {
        let g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        g.as_ref()
            .is_some_and(|l| l.pieces.iter().any(|p| id_of(&p["id"]).as_deref() == Some(id)))
    }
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
    /// Text for Whering to search for, at most 100 characters.
    #[serde(default)]
    pub search: Option<String>,
    /// Only pieces whose category contains this text, in this server's metadata or Whering's own (such as
    /// "shirt" or "short sleeved tshirt"; dashes and spaces match alike). With any filter, pages hold only the
    /// matching pieces, 12 each, and every filter given must match.
    #[serde(default)]
    pub category: Option<String>,
    /// Only pieces whose brand contains this text.
    #[serde(default)]
    pub brand: Option<String>,
    /// Only pieces with any of these colours (metadata or Whering's).
    #[serde(default)]
    pub colours: Vec<String>,
    /// Only pieces with any of these materials (metadata, or Whering's fabrics).
    #[serde(default)]
    pub materials: Vec<String>,
    /// Only pieces with any of these tags (metadata, or Whering's own tags such as round-neck or short-sleeve).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Only pieces with any of these style tags (metadata or Whering's styles).
    #[serde(default)]
    pub style_tags: Vec<String>,
    /// Only pieces for any of these seasons (metadata or Whering's).
    #[serde(default)]
    pub seasons: Vec<String>,
    /// Only pieces for any of these occasions (metadata or Whering's).
    #[serde(default)]
    pub occasions: Vec<String>,
    /// Only pieces whose metadata has these attributes: key to value, such as {"collar": "button-down"}, or "*" for
    /// any value.
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// Only pieces whose metadata does not have these attribute keys yet, such as ["collar"]: what is left to
    /// describe. Combine with category.
    #[serde(default)]
    pub missing_attributes: Vec<String>,
    /// Only pieces whose metadata's fit contains this text.
    #[serde(default)]
    pub fit: Option<String>,
    /// Only pieces whose metadata contains this text anywhere: name, category, brand, tags, attribute values, fit
    /// or notes.
    #[serde(default)]
    pub metadata_text: Option<String>,
    /// true: only pieces with metadata; false: only pieces with none yet.
    #[serde(default)]
    pub has_metadata: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PieceParams {
    /// The piece's id, from `list_wardrobe` or a save's result. Give id or external_id.
    #[serde(default)]
    pub id: Option<String>,
    /// The external_id the piece was saved with (such as WRD-0005), in place of its id.
    #[serde(default)]
    pub external_id: Option<String>,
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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MetadataItem {
    /// The piece's id, from `list_wardrobe`. Give piece_id, external_id or both.
    #[serde(default)]
    pub piece_id: Option<String>,
    /// The external_id the piece was saved with through this server (such as WRD-0005), in place of piece_id.
    #[serde(default)]
    pub external_id: Option<String>,
    /// A short name for the piece, such as "Cactuar tank": at most 100 characters.
    #[serde(default)]
    pub name: Option<String>,
    /// What the piece is, in your words, where Whering's category is wrong or too broad: such as "oxford shirt"
    /// or "chelsea boots". At most 100 characters.
    #[serde(default)]
    pub category: Option<String>,
    /// The brand: at most 100 characters.
    #[serde(default)]
    pub brand: Option<String>,
    /// Its colours, main one first, such as navy or off-white. Lists hold up to 20 values (tags 40) of up to 50
    /// characters, kept in lower case.
    #[serde(default)]
    pub colours: Option<Vec<String>>,
    /// Materials, such as cotton or merino wool.
    #[serde(default)]
    pub materials: Option<Vec<String>>,
    /// Descriptive tags for anything worth finding it by: details, features, looks. Such as button-down collar,
    /// chest pocket, raw hem, cropped, oversized, graphic print, waterproof.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// Garment details as key to value, changed key by key (an empty value removes a key). Use these keys where
    /// they apply, so pieces compare: collar (button-down, spread, mandarin, polo, none), neckline (crew, v-neck,
    /// scoop, turtleneck), sleeve_length (sleeveless, short, three-quarter, long), length (cropped, regular,
    /// longline, midi, maxi), pattern (solid, stripe, check, floral, graphic), closure (buttons, zip, pullover),
    /// pockets, hem, cuffs, rise, leg (skinny, straight, wide), waist, lining, texture, formality (casual,
    /// smart casual, business, formal), warmth (light, mid, warm), layer (base, mid, outer). Keys are lower case
    /// with _ for spaces; at most 30 per piece.
    #[serde(default)]
    pub attributes: Option<BTreeMap<String, String>>,
    /// Style tags, such as minimal, streetwear or preppy.
    #[serde(default)]
    pub style_tags: Option<Vec<String>>,
    /// Seasons it suits, such as summer or transitional.
    #[serde(default)]
    pub seasons: Option<Vec<String>>,
    /// Occasions it suits, such as work, gym or wedding guest.
    #[serde(default)]
    pub occasions: Option<Vec<String>>,
    /// The fit, such as relaxed or slim: at most 100 characters.
    #[serde(default)]
    pub fit: Option<String>,
    /// Styling notes: what it goes with, how to wear it, care. At most 2000 characters.
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetMetadataParams {
    /// Up to 50 pieces, each with the fields to set. An empty list or string clears that field.
    pub items: Vec<MetadataItem>,
    /// Replace each piece's metadata with what is given, clearing the fields left out (for a sync from a sheet).
    /// Without it, fields left out are kept.
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TagEditItem {
    /// The piece's id, from `list_wardrobe`. Give piece_id, external_id or both.
    #[serde(default)]
    pub piece_id: Option<String>,
    /// The external_id the piece was saved with through this server (such as WRD-0005), in place of piece_id.
    #[serde(default)]
    pub external_id: Option<String>,
    /// Tags to add, up to 20, in Whering's form: lower case, words joined by dashes (Point collar is sent as
    /// point-collar). Prefer Whering's own tag names, which get_wardrobe_taxonomy lists under whering.tags, such
    /// as collar, round-neck, short-sleeve, long-sleeve, sleeveless, plain, stripes. A tag the piece has is kept
    /// once.
    #[serde(default)]
    pub add_tags: Vec<String>,
    /// Tags to remove, up to 20. Case, dashes and spaces compare alike; a tag the piece does not have is ignored.
    #[serde(default)]
    pub remove_tags: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateItemsParams {
    /// Up to 25 pieces, each with the tags to add and to remove.
    pub items: Vec<TagEditItem>,
    /// Read each piece and report the tags it would have, without changing anything.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateOutfitParams {
    /// The outfit's pieces, by id from `list_wardrobe`: 1 to 20.
    pub piece_ids: Vec<String>,
    /// A name, such as "Friday office": at most 100 characters.
    #[serde(default)]
    pub name: Option<String>,
    /// Occasions it suits.
    #[serde(default)]
    pub occasions: Vec<String>,
    /// Seasons it suits.
    #[serde(default)]
    pub seasons: Vec<String>,
    /// Notes on wearing it: at most 2000 characters.
    #[serde(default)]
    pub notes: Option<String>,
    /// The same pieces always make the same outfit. With replace, an outfit of these pieces that exists takes this
    /// name, occasions, seasons and notes; without it, it is answered unchanged.
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListOutfitsParams {
    /// Only outfits with this piece in them.
    #[serde(default)]
    pub piece_id: Option<String>,
    /// Only outfits for this occasion.
    #[serde(default)]
    pub occasion: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OutfitIdParams {
    /// The outfit's id, from `create_outfit` or `list_outfits`.
    pub id: String,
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
        out.insert("tags".into(), json!(whering_tags(p)));
        out.insert("styles".into(), json!(strings(&p["styles"])));
        out.insert("fabrics".into(), json!(strings(&p["fabric"])));
        out.insert("is_favorite".into(), p["is_favorite"].clone());
        out.insert("privacy".into(), p["privacy"].clone());
        if let Some(e) = id.as_deref().and_then(|id| self.app.saver.ledger.find_piece(id)) {
            out.insert("saved_by_us".into(), saved_by_us(&e));
        }
        if let Some(m) = id.as_deref().and_then(|id| self.app.overlay.get(id)) {
            out.insert("metadata".into(), json!(m));
        }
        out
    }

    /// The piece a caller names by id, by the external_id it was saved with, or by both (which must
    /// agree). Answers the piece id.
    fn resolve_piece(&self, id: Option<&str>, external_id: Option<&str>) -> Result<String, String> {
        let id = id.map(str::trim).filter(|s| !s.is_empty());
        let ext = external_id.map(str::trim).filter(|s| !s.is_empty());
        if let Some(id) = id {
            if !valid_piece_id(id) {
                return Err("that is not a piece id: 1 to 64 of A-Z a-z 0-9 _ - (list_wardrobe shows them)".into());
            }
        }
        let by_ext = match ext {
            None => None,
            Some(x) => {
                if !valid_external_id(x) {
                    return Err(format!("external_id: {EXTERNAL_ID_RULE}"));
                }
                let saved = self.app.saver.ledger.find_external(Destination::Wardrobe, None, x);
                match saved.and_then(|e| e.id) {
                    Some(piece) => Some(piece),
                    None if id.is_some() => None,
                    None => return Err(format!("no wardrobe piece was saved here with external_id {x}")),
                }
            }
        };
        match (id, by_ext) {
            (Some(id), Some(p)) if p != id => Err(format!(
                "external_id {} was saved as piece {p}, not {id}",
                ext.unwrap_or_default()
            )),
            (Some(id), _) => Ok(id.to_string()),
            (None, Some(p)) => Ok(p),
            (None, None) => Err("give the piece's id or the external_id it was saved with".into()),
        }
    }

    /// Whether Whering has piece `id`: saved by this server, in the last wardrobe read, or found by
    /// asking.
    async fn piece_exists(&self, id: &str) -> Result<bool, WheringError> {
        if self.app.saver.ledger.find_piece(id).is_some() || self.app.wardrobe.holds(id) {
            return Ok(true);
        }
        match self.app.saver.whering.get_piece(id).await {
            Ok(_) => Ok(true),
            Err(WheringError::Api { status: 404, .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The whole wardrobe in one order, as Whering lists it, page after page (up to
    /// [`MAX_WARDROBE_PAGES`]); kept for [`WARDROBE_FRESH`].
    async fn whole_wardrobe(&self, sort: WardrobeSort, search: Option<&str>) -> Result<Listed, WheringError> {
        if let Some(l) = self.app.wardrobe.fresh(sort.as_str(), search) {
            return Ok(l);
        }
        let mut pieces: Vec<Json> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut head = Json::Null;
        let mut truncated = true;
        for page in 0..MAX_WARDROBE_PAGES {
            let mut body = self.app.saver.whering.list_pieces(page, sort.as_str(), search).await?;
            let items = body["pieces"].as_array().cloned().unwrap_or_default();
            let n = items.len();
            let end = body["end"].as_bool().unwrap_or(n < WARDROBE_PAGE_SIZE as usize);
            if page == 0 {
                if let Some(o) = body.as_object_mut() {
                    o.remove("pieces");
                }
                head = body;
            }
            // A piece added while paging moves the others along: keep each once.
            for p in items {
                if id_of(&p["id"]).is_some_and(|id| seen.insert(id)) {
                    pieces.push(p);
                }
            }
            if end || n == 0 {
                truncated = false;
                break;
            }
        }
        let l = Listed {
            at: Instant::now(),
            sort: sort.as_str(),
            search: search.map(str::to_string),
            pieces: Arc::new(pieces),
            head: Arc::new(head),
            truncated,
        };
        self.app.wardrobe.put(l.clone());
        Ok(l)
    }

    /// The tags Whering uses across the wardrobe (its list's filter options), as they compare; `None`
    /// when the list cannot be read.
    async fn wardrobe_tags(&self) -> Option<Vec<String>> {
        let b = self
            .app
            .saver
            .whering
            .list_pieces(0, WardrobeSort::default().as_str(), None)
            .await
            .ok()?;
        Some(
            strings(&b["filtering_options"]["tags"])
                .iter()
                .map(|t| overlay::canon(t))
                .collect(),
        )
    }

    /// One piece's tag edit: read the piece, work out its new tags, and (unless `dry_run`) send them
    /// and check what Whering kept. Answers the result's fields, and whether the Whering link broke.
    async fn edit_tags(
        &self,
        plan: &TagPlan,
        dry_run: bool,
        known: Option<&Vec<String>>,
    ) -> (serde_json::Map<String, Json>, bool) {
        let mut r = serde_json::Map::new();
        let failed = |mut r: serde_json::Map<String, Json>, e: String| {
            r.insert("status".into(), json!("failed"));
            r.insert("error".into(), json!(e));
            r
        };
        let whering = &self.app.saver.whering;
        let body = match whering.get_piece(&plan.id).await {
            Ok(b) => b,
            Err(WheringError::Api { status: 404, .. }) => {
                return (failed(r, "there is no such piece in the wardrobe".into()), false)
            }
            Err(e) => {
                let broken = e.is_link_failure();
                return (failed(r, format!("could not read the piece: {e}")), broken);
            }
        };
        let piece = the_piece(&body);
        let before = whering_tags(piece);
        let after = edited_tags(&before, &plan.add, &plan.remove);
        r.insert("tags_before".into(), json!(before));
        if after.len() > MAX_PIECE_TAGS {
            return (failed(r, format!("a piece keeps at most {MAX_PIECE_TAGS} tags")), false);
        }
        let added = tags_missing_from(&after, &before);
        let removed = tags_missing_from(&before, &after);
        if added.is_empty() && removed.is_empty() {
            r.insert("status".into(), json!("unchanged"));
            r.insert("tags".into(), json!(before));
            return (r, false);
        }
        let styles = strings(&piece["styles"]);
        let in_styles: Vec<String> = removed
            .iter()
            .filter(|t| styles.iter().any(|s| overlay::canon(s) == overlay::canon(t)))
            .cloned()
            .collect();
        let new_here: Vec<String> = match known {
            Some(k) => added
                .iter()
                .filter(|t| !k.contains(&overlay::canon(t)))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        let held = if dry_run {
            r.insert("status".into(), json!("would_update"));
            after
        } else {
            match whering.set_piece_tags(&plan.id, &after).await {
                Ok(resp) => {
                    let piece = the_piece(&resp);
                    let held = if piece["attributes"].is_array() {
                        whering_tags(piece)
                    } else {
                        after.clone()
                    };
                    if held != after {
                        r.insert("tags".into(), json!(held));
                        return (
                            failed(r, "Whering answered, but did not keep the tags as sent".into()),
                            false,
                        );
                    }
                    tracing::info!(piece = %plan.id, added = ?added, removed = ?removed, "whering tags changed");
                    r.insert("status".into(), json!("updated"));
                    held
                }
                Err(e) => {
                    let broken = e.is_link_failure();
                    return (failed(r, format!("Whering refused the change: {e}")), broken);
                }
            }
        };
        r.insert("tags".into(), json!(held));
        r.insert("added".into(), json!(added));
        r.insert("removed".into(), json!(removed));
        if !in_styles.is_empty() {
            r.insert("still_in_styles".into(), json!(in_styles));
        }
        if !new_here.is_empty() {
            r.insert("new_to_this_wardrobe".into(), json!(new_here));
        }
        (r, false)
    }
}

/// The filter a `list_wardrobe` call gives, checked.
fn wardrobe_filter(p: &ListWardrobeParams) -> Result<Filter, String> {
    Filter::new(
        p.category.as_deref(),
        p.brand.as_deref(),
        [
            &p.colours,
            &p.materials,
            &p.tags,
            &p.style_tags,
            &p.seasons,
            &p.occasions,
        ],
        &p.attributes,
        &p.missing_attributes,
        p.fit.as_deref(),
        p.metadata_text.as_deref(),
        p.has_metadata,
    )
}

/// The strings of a Whering list: each string, or each object's name (or label, title, id).
fn strings(v: &Json) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for x in v.as_array().into_iter().flatten() {
        let s = name_of(x).or_else(|| x.get("id").and_then(Json::as_str).map(str::to_string));
        if let Some(s) = s.filter(|s| !s.trim().is_empty()) {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

/// Whering's own tags for a piece, as its apps show them: its `attributes`. Whering's styles are
/// copied into them when it classifies a piece, and stay in `styles` (which cannot be edited) when a
/// tag is removed.
fn whering_tags(p: &Json) -> Vec<String> {
    strings(&p["attributes"])
}

/// A tag to add, in Whering's form: lower case, words joined by dashes.
fn whering_tag(s: &str) -> Result<String, String> {
    let t = overlay::canon(s).replace(' ', "-");
    if t.is_empty() {
        return Err("a tag is empty".into());
    }
    if t.chars().count() > MAX_TAG_CHARS
        || !t
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "a tag is 1 to {MAX_TAG_CHARS} letters a-z, digits and dashes, such as point-collar"
        ));
    }
    Ok(t)
}

/// The tags an item adds and removes, checked: the added ones in Whering's form, the removed ones
/// as they compare (`overlay::canon`).
fn tag_edit(add: &[String], remove: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    if add.is_empty() && remove.is_empty() {
        return Err("give add_tags, remove_tags or both".into());
    }
    if add.len() > MAX_TAGS_PER_EDIT || remove.len() > MAX_TAGS_PER_EDIT {
        return Err(format!(
            "at most {MAX_TAGS_PER_EDIT} add_tags and {MAX_TAGS_PER_EDIT} remove_tags per piece"
        ));
    }
    let mut adds: Vec<String> = Vec::new();
    for (i, a) in add.iter().enumerate() {
        let t = whering_tag(a).map_err(|e| format!("add_tags[{i}]: {e}"))?;
        if !adds.contains(&t) {
            adds.push(t);
        }
    }
    let mut removes: Vec<String> = Vec::new();
    for (i, r) in remove.iter().enumerate() {
        let t = overlay::canon(r);
        if t.is_empty() || t.chars().count() > 2 * MAX_TAG_CHARS {
            return Err(format!("remove_tags[{i}]: a tag is 1 to {MAX_TAG_CHARS} characters"));
        }
        if !removes.contains(&t) {
            removes.push(t);
        }
    }
    if let Some(t) = adds.iter().find(|a| removes.contains(&overlay::canon(a))) {
        return Err(format!("{t} is in both add_tags and remove_tags"));
    }
    Ok((adds, removes))
}

/// `before` with the `remove` tags taken out (compared as `overlay::canon` does) and the `add` ones
/// it lacks put at the end.
fn edited_tags(before: &[String], add: &[String], remove: &[String]) -> Vec<String> {
    let mut out: Vec<String> = before
        .iter()
        .filter(|t| !remove.contains(&overlay::canon(t)))
        .cloned()
        .collect();
    for a in add {
        if !out.iter().any(|t| overlay::canon(t) == overlay::canon(a)) {
            out.push(a.clone());
        }
    }
    out
}

/// The tags of `of` that `other` lacks, compared as `overlay::canon` does.
fn tags_missing_from(of: &[String], other: &[String]) -> Vec<String> {
    of.iter()
        .filter(|t| !other.iter().any(|o| overlay::canon(o) == overlay::canon(t)))
        .cloned()
        .collect()
}

/// A piece in an answer: the piece itself, or wrapped as `{piece}`.
fn the_piece(body: &Json) -> &Json {
    if body.get("id").is_none() && body["piece"].is_object() {
        &body["piece"]
    } else {
        body
    }
}

/// One piece's tag edit, ready to go.
struct TagPlan {
    slot: usize,
    id: String,
    add: Vec<String>,
    remove: Vec<String>,
}

/// What Whering says of a piece, as filters compare it.
fn native(p: &Json) -> overlay::Native {
    let canon = |v: Vec<String>| -> Vec<String> { v.iter().map(|s| overlay::canon(s)).collect() };
    let mut categories = Vec::new();
    for k in ["tax", "piece_category", "piece_subcategory"] {
        if let Some(s) = name_of(&p[k]) {
            categories.push(overlay::canon(&s));
        }
    }
    let mut colours = canon(strings(&p["colours"]));
    colours.extend(
        p["colours"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("id").and_then(Json::as_str))
            .map(overlay::canon),
    );
    overlay::Native {
        categories,
        brand: name_of(&p["brand"]).map(|b| overlay::canon(&b)),
        colours,
        materials: canon(strings(&p["fabric"])),
        tags: canon(whering_tags(p)),
        style_tags: canon(strings(&p["styles"])),
        seasons: canon(strings(&p["season"])),
        occasions: canon(strings(&p["occasions"])),
    }
}

/// An outfit as the outfit tools show it.
fn outfit_json(o: &Outfit) -> Json {
    json!(o)
}

/// How many pieces have each value, most first.
fn counts<'a>(values: impl Iterator<Item = &'a String>) -> Json {
    let mut m: BTreeMap<&str, usize> = BTreeMap::new();
    for v in values {
        *m.entry(v.as_str()).or_default() += 1;
    }
    let mut v: Vec<(&str, usize)> = m.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    Json::Array(v.into_iter().map(|(k, n)| json!({"value": k, "pieces": n})).collect())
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
        let out = self
            .run_batch(Target::Wardrobe, items, p.image_files, p.dry_run, p.force)
            .await;
        if !p.dry_run {
            self.app.wardrobe.clear();
        }
        out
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
    /// carries `saved_by_us` (its external_id, when, and the image's sha256); one with metadata from
    /// set_piece_metadata carries `metadata`. Filter by that metadata (seasons, occasions, style_tags, materials,
    /// fit, metadata_text, has_metadata) and the pages hold only the matching pieces, with `matched` their count;
    /// has_metadata: false lists the pieces not yet described.
    #[tool(annotations(title = "List wardrobe", read_only_hint = true, open_world_hint = true))]
    async fn list_wardrobe(
        &self,
        Parameters(Args(p)): Parameters<Args<ListWardrobeParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let search = p.search.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if search.is_some_and(|s| s.chars().count() > 100) {
            return fail("search is at most 100 characters");
        }
        let filter = match wardrobe_filter(&p) {
            Ok(f) => f,
            Err(e) => return fail(e),
        };
        if filter.is_active() {
            let all = match self.whole_wardrobe(p.sort, search).await {
                Ok(l) => l,
                Err(e) => return self.whering_failure(&e),
            };
            let meta = self.app.overlay.pieces();
            let matched: Vec<&Json> = all
                .pieces
                .iter()
                .filter(|x| {
                    let m = id_of(&x["id"]).and_then(|id| meta.get(&id)).map(|r| &r.fields);
                    filter.matches(m, &native(x))
                })
                .collect();
            let size = WARDROBE_PAGE_SIZE as usize;
            let start = (p.page as usize).saturating_mul(size);
            let pieces: Vec<Json> = matched
                .iter()
                .skip(start)
                .take(size)
                .map(|x| Json::Object(self.piece_summary(x)))
                .collect();
            let head = &all.head;
            let mut out = json!({
                "page": p.page,
                "end": start.saturating_add(size) >= matched.len(),
                "total": head["total"],
                "matched": matched.len(),
                "archived_total": head["archived_total"],
                "unarchived_total": head["unarchived_total"],
                "pieces": pieces,
            });
            if all.truncated {
                out["truncated"] = json!(format!(
                    "only the first {} pieces were read and filtered",
                    all.pieces.len()
                ));
            }
            return ok(out);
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

    /// One piece of the user's Whering wardrobe, by id or by the external_id it was saved with: what
    /// `list_wardrobe` shows, with its size, season, times worn, price, care details and comments, this server's
    /// metadata for it, and the outfits it is in.
    #[tool(annotations(title = "Get wardrobe piece", read_only_hint = true, open_world_hint = true))]
    async fn get_wardrobe_piece(
        &self,
        Parameters(Args(p)): Parameters<Args<PieceParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = match self.resolve_piece(p.id.as_deref(), p.external_id.as_deref()) {
            Ok(id) => id,
            Err(e) => return fail(e),
        };
        let id = id.as_str();
        let body = match self.app.saver.whering.get_piece(id).await {
            Ok(b) => b,
            Err(e) => return self.whering_failure(&e),
        };
        let piece = the_piece(&body);
        let mut out = self.piece_summary(piece);
        let saved = out.remove("saved_by_us");
        let meta = out.remove("metadata");
        for k in ["size", "season", "worn_count", "price", "care_details", "comments"] {
            out.insert(k.into(), piece[k].clone());
        }
        if let Some(s) = saved {
            out.insert("saved_by_us".into(), s);
        }
        if let Some(m) = meta {
            out.insert("metadata".into(), m);
        }
        let outfits: Vec<Json> = self
            .app
            .overlay
            .outfits()
            .iter()
            .filter(|o| o.piece_ids.iter().any(|x| x == id))
            .map(|o| json!({"id": o.id, "name": o.name}))
            .collect();
        if !outfits.is_empty() {
            out.insert("outfits".into(), Json::Array(outfits));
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

    /// The vocabulary in use, to describe and filter pieces with: Whering's own filter options for the wardrobe
    /// (its categories, colours, fabrics, tags and the rest), the values this server's metadata uses (categories,
    /// brands, colours, materials, tags, attributes by key, style tags, seasons, occasions, fits) with how many
    /// pieces have each, and the attribute keys to use. Reuse these values when describing pieces, so they filter
    /// alike.
    #[tool(annotations(title = "Get wardrobe taxonomy", read_only_hint = true, open_world_hint = true))]
    async fn get_wardrobe_taxonomy(&self) -> Result<CallToolResult, ErrorData> {
        let mut out = serde_json::Map::new();
        match self
            .app
            .saver
            .whering
            .list_pieces(0, WardrobeSort::default().as_str(), None)
            .await
        {
            Ok(b) => {
                out.insert("whering".into(), b["filtering_options"].clone());
                out.insert("whering_total".into(), b["total"].clone());
            }
            Err(e) => {
                if e.is_link_failure() {
                    self.app.saver.metrics.link(false);
                }
                out.insert("whering".into(), Json::Null);
                out.insert("whering_problem".into(), json!(e.to_string()));
            }
        }
        let meta = self.app.overlay.pieces();
        let fields: Vec<&overlay::Fields> = meta.values().map(|r| &r.fields).collect();
        let mut by_key: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
        for f in &fields {
            for (k, v) in &f.attributes {
                by_key.entry(k.as_str()).or_default().push(v);
            }
        }
        let attributes: serde_json::Map<String, Json> = by_key
            .into_iter()
            .map(|(k, vs)| (k.to_string(), counts(vs.into_iter())))
            .collect();
        out.insert(
            "metadata".into(),
            json!({
                "pieces": fields.len(),
                "categories": counts(fields.iter().filter_map(|f| f.category.as_ref())),
                "brands": counts(fields.iter().filter_map(|f| f.brand.as_ref())),
                "colours": counts(fields.iter().flat_map(|f| f.colours.iter())),
                "materials": counts(fields.iter().flat_map(|f| f.materials.iter())),
                "tags": counts(fields.iter().flat_map(|f| f.tags.iter())),
                "attributes": attributes,
                "style_tags": counts(fields.iter().flat_map(|f| f.style_tags.iter())),
                "seasons": counts(fields.iter().flat_map(|f| f.seasons.iter())),
                "occasions": counts(fields.iter().flat_map(|f| f.occasions.iter())),
                "fits": counts(fields.iter().filter_map(|f| f.fit.as_ref())),
            }),
        );
        out.insert("suggested_attributes".into(), json!(overlay::SUGGESTED_ATTRIBUTES));
        out.insert("outfits".into(), json!(self.app.overlay.outfits().len()));
        ok(Json::Object(out))
    }

    /// Describe wardrobe pieces in this server's own metadata, which is never sent to Whering: a name, category,
    /// brand, colours, materials, tags, attributes (garment details such as collar, neckline, sleeve_length,
    /// pattern), style tags, seasons, occasions, fit and styling notes. Whering's own tags are often missing or
    /// thin: describe what the photo shows. Reuse the values get_wardrobe_taxonomy lists. Up to 50 pieces per
    /// call, each by piece_id or by the external_id it was saved with. Attributes change key by key. Fields left out are kept (or, with replace, cleared); an empty list or
    /// string clears a field. Each piece must be in the wardrobe. Returns one result per item: set, unchanged,
    /// cleared (no metadata left) or failed, with the metadata now.
    #[tool(annotations(
        title = "Set piece metadata",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn set_piece_metadata(
        &self,
        Parameters(Args(p)): Parameters<Args<SetMetadataParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        if p.items.is_empty() || p.items.len() > MAX_METADATA_ITEMS {
            return fail(format!("give 1 to {MAX_METADATA_ITEMS} items"));
        }
        let mut results: Vec<serde_json::Map<String, Json>> = Vec::new();
        let mut changes: Vec<(usize, String, FieldsIn)> = Vec::new();
        for (i, item) in p.items.into_iter().enumerate() {
            let mut r = serde_json::Map::new();
            if let Some(x) = item.external_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                r.insert("external_id".into(), json!(x));
            }
            let change = FieldsIn {
                name: item.name,
                category: item.category,
                brand: item.brand,
                colours: item.colours,
                materials: item.materials,
                tags: item.tags,
                attributes: item.attributes,
                style_tags: item.style_tags,
                seasons: item.seasons,
                occasions: item.occasions,
                fit: item.fit,
                notes: item.notes,
            };
            let checked = self
                .resolve_piece(item.piece_id.as_deref(), item.external_id.as_deref())
                .and_then(|id| overlay::apply(None, &change, true).map(|_| id))
                .and_then(|id| {
                    if changes.iter().any(|(_, x, _)| *x == id) {
                        Err(format!("piece {id} is in this call twice"))
                    } else {
                        Ok(id)
                    }
                });
            let id = match checked {
                Ok(id) => id,
                Err(e) => {
                    r.insert("status".into(), json!("failed"));
                    r.insert("error".into(), json!(e));
                    results.push(r);
                    continue;
                }
            };
            r.insert("piece_id".into(), json!(id));
            match self.piece_exists(&id).await {
                Ok(true) => {
                    changes.push((i, id, change));
                }
                Ok(false) => {
                    r.insert("status".into(), json!("failed"));
                    r.insert("error".into(), json!("there is no such piece in the wardrobe"));
                }
                Err(e) => {
                    if e.is_link_failure() {
                        self.app.saver.metrics.link(false);
                    }
                    r.insert("status".into(), json!("failed"));
                    r.insert("error".into(), json!(format!("could not check the piece: {e}")));
                }
            }
            results.push(r);
        }
        if !changes.is_empty() {
            let slots: Vec<usize> = changes.iter().map(|(i, _, _)| *i).collect();
            let batch = changes.into_iter().map(|(_, id, c)| (id, c)).collect();
            let done = match self.app.overlay.set(batch, p.replace, Utc::now()) {
                Ok(Ok(d)) => d,
                Ok(Err(e)) => return fail(e),
                Err(e) => {
                    tracing::error!(error = %e, "the overlay cannot be written");
                    return fail("this server could not store the metadata; nothing was changed");
                }
            };
            for (slot, d) in slots.into_iter().zip(done) {
                let r = &mut results[slot];
                match d {
                    Ok((outcome, rec)) => {
                        r.insert("status".into(), json!(outcome));
                        r.insert("metadata".into(), json!(rec));
                    }
                    Err(e) => {
                        r.insert("status".into(), json!("failed"));
                        r.insert("error".into(), json!(e));
                    }
                }
            }
        }
        let results: Vec<Json> = results.into_iter().map(Json::Object).collect();
        ok(json!({ "results": results }))
    }

    /// Change Whering's own tags on wardrobe pieces: the Tags the Whering app shows (`tags` in list_wardrobe and
    /// get_wardrobe_piece), unlike set_piece_metadata, which stays on this server. Up to 25 pieces per call, each by
    /// piece_id or by the external_id it was saved with, with tags to add and to remove (up to 20 each). Prefer
    /// Whering's own tag names (get_wardrobe_taxonomy, whering.tags) such as collar, round-neck, long-sleeve or
    /// short-sleeve; a new name is kept as sent, in lower case with dashes, and is reported as new_to_this_wardrobe.
    /// Pieces go one at a time, about a second apart; use dry_run to see the tags each piece would get, and confirm
    /// with the user before removing tags from many pieces. Whering's styles (`styles`), category, colours, fabrics
    /// and privacy cannot be changed here: a removed tag that is also one of the piece's styles is reported as
    /// still_in_styles. Returns one result per item: updated, unchanged, would_update (dry run), failed or
    /// not_attempted (send those again), with the tags before and after.
    #[tool(annotations(
        title = "Update wardrobe items",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn update_wardrobe_items(
        &self,
        Parameters(Args(p)): Parameters<Args<UpdateItemsParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        if p.items.is_empty() || p.items.len() > MAX_TAG_EDITS {
            return fail(format!("give 1 to {MAX_TAG_EDITS} items"));
        }
        // Every item is checked before anything is sent; a mistake is that item's failure.
        let mut results: Vec<serde_json::Map<String, Json>> = Vec::new();
        let mut plans: Vec<TagPlan> = Vec::new();
        for (slot, item) in p.items.iter().enumerate() {
            let mut r = serde_json::Map::new();
            if let Some(x) = item.external_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                r.insert("external_id".into(), json!(x));
            }
            let checked = self
                .resolve_piece(item.piece_id.as_deref(), item.external_id.as_deref())
                .and_then(|id| {
                    if plans.iter().any(|x| x.id == id) {
                        Err(format!("piece {id} is in this call twice"))
                    } else {
                        Ok(id)
                    }
                })
                .and_then(|id| tag_edit(&item.add_tags, &item.remove_tags).map(|(a, rm)| (id, a, rm)));
            match checked {
                Ok((id, add, remove)) => {
                    r.insert("piece_id".into(), json!(id));
                    plans.push(TagPlan { slot, id, add, remove });
                }
                Err(e) => {
                    r.insert("status".into(), json!("failed"));
                    r.insert("error".into(), json!(e));
                }
            }
            results.push(r);
        }
        let known = if plans.iter().any(|x| !x.add.is_empty()) {
            self.wardrobe_tags().await
        } else {
            None
        };
        let started = Instant::now();
        let mut gate = self.app.edits.0.lock().await;
        let mut stop: Option<&str> = None;
        let mut changed = false;
        for plan in &plans {
            let r = &mut results[plan.slot];
            let wait = gate.map_or(Duration::ZERO, |t| {
                (t + EDIT_GAP).saturating_duration_since(Instant::now())
            });
            if stop.is_none() && started.elapsed() + wait + EDIT_ROOM > EDIT_BUDGET {
                stop = Some("this call's time budget ran out; send this item again");
            }
            if let Some(why) = stop {
                r.insert("status".into(), json!("not_attempted"));
                r.insert("error".into(), json!(why));
                continue;
            }
            tokio::time::sleep(wait).await;
            let (out, broken) = self.edit_tags(plan, p.dry_run, known.as_ref()).await;
            *gate = Some(Instant::now());
            if broken {
                self.app.saver.metrics.link(false);
                stop = Some("the Whering link is broken (see whering_status); nothing more was sent");
            }
            if let Some(s) = out.get("status").and_then(Json::as_str) {
                self.app.saver.metrics.item("tags", s);
                changed |= s == "updated";
            }
            r.extend(out);
        }
        drop(gate);
        if changed {
            self.app.wardrobe.clear();
        }
        let results: Vec<Json> = results.into_iter().map(Json::Object).collect();
        ok(json!({ "dry_run": p.dry_run, "results": results }))
    }

    /// Keep an outfit: 1 to 20 wardrobe pieces by id, with an optional name, occasions, seasons and notes. It is
    /// kept on this server only and does not appear in the Whering app. The same pieces always make the same
    /// outfit: created, or exists (answered unchanged), or with replace, updated. Each piece must be in the
    /// wardrobe.
    #[tool(annotations(
        title = "Create outfit",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn create_outfit(
        &self,
        Parameters(Args(p)): Parameters<Args<CreateOutfitParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let o = match overlay::outfit_fields(&OutfitIn {
            piece_ids: p.piece_ids,
            name: p.name,
            occasions: p.occasions,
            seasons: p.seasons,
            notes: p.notes,
        }) {
            Ok(o) => o,
            Err(e) => return fail(e),
        };
        let mut missing = Vec::new();
        for id in &o.piece_ids {
            match self.piece_exists(id).await {
                Ok(true) => {}
                Ok(false) => missing.push(id.clone()),
                Err(e) => {
                    if e.is_link_failure() {
                        self.app.saver.metrics.link(false);
                    }
                    return fail(format!("could not check piece {id}: {e}"));
                }
            }
        }
        if !missing.is_empty() {
            return fail(format!("not in the wardrobe: {}", missing.join(", ")));
        }
        match self.app.overlay.add_outfit(o, p.replace, Utc::now()) {
            Ok(Ok((status, outfit))) => ok(json!({"status": status, "outfit": outfit_json(&outfit)})),
            Ok(Err(e)) => fail(e),
            Err(e) => {
                tracing::error!(error = %e, "the overlay cannot be written");
                fail("this server could not store the outfit")
            }
        }
    }

    /// The outfits kept with create_outfit, newest first: each one's id, name, piece ids, occasions, seasons and
    /// notes. Optionally only those with a given piece, or for a given occasion. Makes no Whering call;
    /// get_wardrobe_piece shows a piece.
    #[tool(annotations(title = "List outfits", read_only_hint = true, open_world_hint = false))]
    async fn list_outfits(
        &self,
        Parameters(Args(p)): Parameters<Args<ListOutfitsParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let piece = p.piece_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let occasion = p
            .occasion
            .as_deref()
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase())
            .filter(|s| !s.is_empty());
        let outfits: Vec<Json> = self
            .app
            .overlay
            .outfits()
            .iter()
            .filter(|o| piece.is_none_or(|id| o.piece_ids.iter().any(|x| x == id)))
            .filter(|o| occasion.as_deref().is_none_or(|w| o.occasions.iter().any(|x| x == w)))
            .map(outfit_json)
            .collect();
        ok(json!({"total": outfits.len(), "outfits": outfits}))
    }

    /// Delete an outfit kept with create_outfit, by id. Its pieces stay in the wardrobe.
    #[tool(annotations(
        title = "Delete outfit",
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = true,
        open_world_hint = false
    ))]
    async fn delete_outfit(
        &self,
        Parameters(Args(p)): Parameters<Args<OutfitIdParams>>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = p.id.trim();
        match self.app.overlay.delete_outfit(id) {
            Ok(deleted) => ok(json!({"id": id, "deleted": deleted})),
            Err(e) => {
                tracing::error!(error = %e, "the overlay cannot be written");
                fail("this server could not delete the outfit")
            }
        }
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
    fn tags_in_whering_form() {
        assert_eq!(whering_tag(" Point  Collar ").unwrap(), "point-collar");
        assert_eq!(whering_tag("short_sleeve").unwrap(), "short-sleeve");
        assert_eq!(whering_tag("T-Shirt").unwrap(), "t-shirt");
        assert_eq!(whering_tag("3-button").unwrap(), "3-button");
        for bad in ["", " - ", "café", "a&b", "collar!", &"x".repeat(51)] {
            assert!(whering_tag(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tag_edits_compare_as_canon_and_keep_order() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (add, remove) = tag_edit(&s(&["Collar", "collar", "point collar"]), &s(&["STREET", "street"])).unwrap();
        assert_eq!(
            (add.clone(), remove.clone()),
            (s(&["collar", "point-collar"]), s(&["street"]))
        );
        let before = s(&["short-sleeve", "Street", "minimal", "Collar"]);
        assert_eq!(
            edited_tags(&before, &add, &remove),
            s(&["short-sleeve", "minimal", "Collar", "point-collar"])
        );
        assert_eq!(
            tags_missing_from(&before, &edited_tags(&before, &add, &remove)),
            s(&["Street"])
        );
        assert!(tag_edit(&[], &[]).is_err());
        assert!(tag_edit(&s(&["collar"]), &s(&["Collar"])).unwrap_err().contains("both"));
        assert!(tag_edit(&vec!["a".to_string(); 21], &[]).is_err());
        assert!(tag_edit(&[], &s(&[" "])).unwrap_err().starts_with("remove_tags[0]"));
    }

    #[test]
    fn whering_tags_are_its_attributes() {
        let p = json!({"attributes": ["round-neck", "minimal"], "styles": ["minimal", "street"]});
        assert_eq!(whering_tags(&p), vec!["round-neck", "minimal"]);
        assert_eq!(the_piece(&json!({"piece": {"id": "a"}}))["id"], json!("a"));
        assert_eq!(the_piece(&json!({"id": "b", "piece": {"id": "a"}}))["id"], json!("b"));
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
