//! The MCP tools.

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value as Json};

use crate::extension::{self, LIST_PAGE_SIZE};
use crate::ledger::Action;
use crate::product::PageReader;
use crate::saver::{ItemIn, Saver, Target};
use crate::whering::{Page, WheringError};

const INSTRUCTIONS: &str = "This server saves clothes to the user's Whering account the way Whering's own \
browser extension does: an image and the product page it came from, to the wardrobe, a wishlist folder or a \
moodboard. Whering removes the background and classifies each piece itself; there is no brand, price or \
category to send. Use `find_product_images` to get candidate image URLs from a product page (many retailers \
block it; if so, pass image URLs you found yourself), then a save tool with up to 10 items per call. Saves go \
at a person's pace, several seconds apart, with hourly and daily caps; when a call runs out of time or hits a \
cap, unattempted items are reported, and sending the same batch again skips what was saved. Prefer the \
product's main photo, of the item alone, at the largest size offered. Saves cannot be undone here (the \
extension cannot either): confirm the list with the user before saving many items, and use `dry_run` to check \
images first. New wardrobe pieces are public by default. This server cannot list, edit or delete wardrobe \
pieces; the user does that in the Whering app.";

/// The most list pages read for one list call (10 per page, as the extension asks).
const MAX_LIST_PAGES: u32 = 20;

pub struct App {
    pub saver: Saver,
    pub pages: PageReader,
}

#[derive(Clone)]
pub struct WardrobeServer {
    app: Arc<App>,
    tool_router: ToolRouter<WardrobeServer>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PageParams {
    /// The product page's URL.
    pub url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShopItem {
    /// The image to save: the product photo's URL (http or https).
    pub image_url: String,
    /// The product page the image is from. Whering keeps it as the piece's shop link.
    pub shop_link: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveToWardrobeParams {
    /// Up to 10 items, each an image and its product page.
    pub items: Vec<ShopItem>,
    /// Fetch and check the images and report what would be saved, without saving anything.
    #[serde(default)]
    pub dry_run: bool,
    /// Save even images this server has already saved here.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveToWishlistParams {
    /// The wishlist folder's name, as `list_wishlist_folders` shows it.
    pub folder: String,
    /// Up to 10 items, each an image and its product page.
    pub items: Vec<ShopItem>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddToMoodboardParams {
    /// The moodboard's id, from `list_moodboards` or `create_moodboard`.
    pub moodboard_id: String,
    /// Up to 10 image URLs.
    pub image_urls: Vec<String>,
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

fn ok(v: Json) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::structured(v))
}

fn fail(msg: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(msg.into())]))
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
        dry_run: bool,
        force: bool,
    ) -> Result<CallToolResult, ErrorData> {
        match self.app.saver.save(target, items, dry_run, force).await {
            Ok(out) => ok(serde_json::to_value(out).unwrap_or_default()),
            Err(e) => fail(e),
        }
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
                    "matches_extension_version": extension::EXTENSION_VERSION,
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
                    "matches_extension_version": extension::EXTENSION_VERSION,
                }))
            }
        }
    }

    /// Candidate product images on a product page (social and structured-data images first, then large
    /// `<img>`s), and the shop link to save them with. Many retailers refuse a server's request; then
    /// `blocked` says so and you should pass image URLs you found yourself. Makes no Whering call.
    #[tool(annotations(title = "Find product images", read_only_hint = true, open_world_hint = true))]
    async fn find_product_images(&self, Parameters(p): Parameters<PageParams>) -> Result<CallToolResult, ErrorData> {
        match self.app.pages.read(&p.url).await {
            Ok(page) => ok(serde_json::to_value(page).unwrap_or_default()),
            Err(e) => fail(e),
        }
    }

    /// Save clothes to the Whering wardrobe, as the extension's "Add to wardrobe": up to 10 images, each with
    /// its product page. Each image must be over 200 px on its shorter side and not an SVG. Returns one result
    /// per item: saved (with the piece id), duplicate, skipped (with the reason), failed, or not_attempted.
    #[tool(annotations(
        title = "Save to wardrobe",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn save_to_wardrobe(
        &self,
        Parameters(p): Parameters<SaveToWardrobeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let items = p
            .items
            .into_iter()
            .map(|i| ItemIn {
                image_url: i.image_url,
                shop_link: Some(i.shop_link),
            })
            .collect();
        self.run_batch(Target::Wardrobe, items, p.dry_run, p.force).await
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
    async fn create_wishlist_folder(&self, Parameters(p): Parameters<NameParams>) -> Result<CallToolResult, ErrorData> {
        match self.app.saver.create(Action::CreateFolder, &p.name).await {
            Ok(_) => ok(json!({"created": {"name": p.name.trim()}})),
            Err(e) => fail(e),
        }
    }

    /// Save clothes to a Whering wishlist folder, as the extension's wishlist "Add": up to 10 images, each with
    /// its product page.
    #[tool(annotations(
        title = "Save to wishlist",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn save_to_wishlist(
        &self,
        Parameters(p): Parameters<SaveToWishlistParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let folder = p.folder.trim().to_string();
        if folder.is_empty() {
            return fail("name the wishlist folder (list_wishlist_folders shows them)");
        }
        let items = p
            .items
            .into_iter()
            .map(|i| ItemIn {
                image_url: i.image_url,
                shop_link: Some(i.shop_link),
            })
            .collect();
        self.run_batch(Target::Wishlist { folder }, items, p.dry_run, p.force)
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
    async fn create_moodboard(&self, Parameters(p): Parameters<NameParams>) -> Result<CallToolResult, ErrorData> {
        match self.app.saver.create(Action::CreateMoodboard, &p.name).await {
            Ok(b) => ok(json!({"created": {"id": b["id"], "name": b["name"]}})),
            Err(e) => fail(e),
        }
    }

    /// Add images to a Whering moodboard, as the extension's moodboard "Add": up to 10 image URLs.
    #[tool(annotations(
        title = "Add to moodboard",
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        open_world_hint = true
    ))]
    async fn add_to_moodboard(
        &self,
        Parameters(p): Parameters<AddToMoodboardParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = p.moodboard_id.trim().to_string();
        let items = p
            .image_urls
            .into_iter()
            .map(|u| ItemIn {
                image_url: u,
                shop_link: None,
            })
            .collect();
        self.run_batch(Target::Moodboard { id }, items, p.dry_run, p.force)
            .await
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
