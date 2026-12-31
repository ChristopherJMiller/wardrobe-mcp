//! Whering's API, as the extension's client class calls it, and nothing more.
//!
//! Each method here is one of the extension's (`userByID`, `getWishlistFolders`,
//! `getMoodboards`, `createMoodboard`, `updateMoodboard`, `createWishlistFolder`,
//! `createWishlistItem`, `createPiece`, `uploadSingleImage`), with the same method, path, query
//! and body. Requests carry `Authorization: Bearer <Firebase ID token>`; JSON bodies are sent with
//! `Content-Type: application/json`. A non-2xx answer is an error whose message is the body's
//! `error` string when there is one, as the extension reports it.
//!
//! Two of the extension's calls are left out on purpose: `piece/bulk` (`createPieces`), which the
//! extension defines but never calls, and uploads by `url` or `base64`, which it never sends.
//!
//! One departure, tried against the real API (2026-12-30): `createPiece` may leave out
//! `shop_link`. Whering answers 201 and stores `shop_link: null`.
//!
//! Two reads come from Whering's web app (app.whering.co.uk), not the extension, which has no way
//! to list a wardrobe: [`Whering::list_pieces`] and [`Whering::get_piece`], with the query the web
//! app sends. The extension's fingerprint does not cover them and the drift check cannot see a
//! change to them; it would show as `wardrobe_whering_responses_total{class="client"}`.
//!
//! One call is neither's: [`Whering::set_piece_tags`], `PATCH piece/{id}?userId {attributes}`.
//! Neither the extension nor the web app edits a piece; this was found by trying it on a test
//! piece (2026-12-30). Whering replaces the piece's `attributes` (the tags its apps show) with the
//! list sent, leaves every other field as it was, drops fields it does not take (`styles` is one),
//! and answers the piece. Nothing watches it for drift either.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};

use crate::extension::Destination;
use crate::firebase::{LinkError, Session};
use crate::metrics::Metrics;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WheringError {
    #[error(transparent)]
    Link(#[from] LinkError),
    /// Whering answered with an error.
    #[error("Whering answered HTTP {status}: {message}")]
    Api { status: u16, message: String },
    #[error("cannot reach Whering: {0}")]
    Transport(String),
    #[error("Whering's answer was not what the extension expects: {0}")]
    Unexpected(String),
    /// A request this server will not send.
    #[error("{0}")]
    Invalid(String),
}

impl WheringError {
    /// Whether this means the link itself is broken (as opposed to one request failing).
    pub fn is_link_failure(&self) -> bool {
        matches!(self, WheringError::Link(LinkError::Revoked(_)))
            || matches!(self, WheringError::Api { status: 401, .. })
    }
}

pub struct Whering {
    http: reqwest::Client,
    session: Arc<Session>,
    metrics: Arc<Metrics>,
}

/// The web app's wardrobe page size.
pub const WARDROBE_PAGE_SIZE: u32 = 12;

/// The orders the web app offers for the wardrobe.
pub const WARDROBE_SORTS: [&str; 6] = [
    "createdAt-desc",
    "createdAt-asc",
    "wornCount-desc",
    "wornCount-asc",
    "costPerWear-desc",
    "costPerWear-asc",
];

/// A page of a destination list, as Whering returns it.
#[derive(Debug, Clone)]
pub struct Page {
    pub items: Vec<Json>,
    pub end: bool,
}

impl Whering {
    pub fn new(session: Arc<Session>, metrics: Arc<Metrics>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("static HTTP client settings");
        Whering { http, session, metrics }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    fn url(&self, path: &str) -> Result<url::Url, WheringError> {
        self.session
            .endpoints()
            .api
            .join(path)
            .map_err(|e| WheringError::Unexpected(e.to_string()))
    }

    /// Send with the bearer token, and read the JSON answer (`.then(Re)`, which is `t.json()`).
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Json, WheringError> {
        // Every call goes through here, so the link gauge follows each token refresh, not only status checks.
        let token = match self.session.token().await {
            Ok(t) => {
                self.metrics.link(true);
                t
            }
            Err(e) => {
                if matches!(e, LinkError::Revoked(_)) {
                    self.metrics.link(false);
                }
                return Err(e.into());
            }
        };
        let resp = match req.bearer_auth(&token.id_token).send().await {
            Ok(r) => r,
            Err(e) => {
                self.metrics.whering("transport");
                return Err(WheringError::Transport(e.without_url().to_string()));
            }
        };
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let body: Json = serde_json::from_str(&text).unwrap_or(Json::Null);
        if !status.is_success() {
            self.metrics.whering(match status.as_u16() {
                401 | 403 => "auth",
                400..=499 => "client",
                _ => "server",
            });
            if status.as_u16() == 401 {
                self.session.invalidate().await;
            }
            let message = body["error"]
                .as_str()
                .map(str::to_string)
                .or_else(|| body["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| status.canonical_reason().unwrap_or("error").to_string());
            return Err(WheringError::Api {
                status: status.as_u16(),
                message,
            });
        }
        self.metrics.whering("ok");
        Ok(body)
    }

    fn json_post(&self, path: &str, body: Json) -> Result<reqwest::RequestBuilder, WheringError> {
        Ok(self
            .http
            .post(self.url(path)?)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string()))
    }

    /// The signed-in uid (from the ID token).
    pub async fn uid(&self) -> Result<String, WheringError> {
        Ok(self.session.token().await?.uid)
    }

    /// `userByID`: `GET users/{uid}`.
    pub async fn user_by_id(&self, uid: &str) -> Result<Json, WheringError> {
        let req = self.http.get(self.url(&format!("users/{uid}"))?);
        self.send(req).await
    }

    async fn list(&self, path: &str, key: &str, page: u32, limit: u32) -> Result<Page, WheringError> {
        let uid = self.uid().await?;
        let mut url = self.url(path)?;
        // URLSearchParams({page, limit, userId}), in that order.
        url.query_pairs_mut()
            .append_pair("page", &page.to_string())
            .append_pair("limit", &limit.to_string())
            .append_pair("userId", &uid);
        let body = self.send(self.http.get(url)).await?;
        let items = body[key]
            .as_array()
            .cloned()
            .ok_or_else(|| WheringError::Unexpected(format!("{path} returned no `{key}` list")))?;
        let end = body["end"].as_bool().unwrap_or(items.len() < limit as usize);
        Ok(Page { items, end })
    }

    /// `getWishlistFolders`: `GET wishlists/folders?page&limit&userId`, answering `{folders}`.
    pub async fn get_wishlist_folders(&self, page: u32, limit: u32) -> Result<Page, WheringError> {
        self.list("wishlists/folders", "folders", page, limit).await
    }

    /// `getMoodboards`: `GET moodboards?page&limit&userId`, answering `{moodboards}`.
    pub async fn get_moodboards(&self, page: u32, limit: u32) -> Result<Page, WheringError> {
        self.list("moodboards", "moodboards", page, limit).await
    }

    /// `createWishlistFolder`: `POST wishlists/folders {folder_name, items_to_add: []}`. The extension
    /// treats an answer carrying `message` as a failure.
    pub async fn create_wishlist_folder(&self, name: &str) -> Result<Json, WheringError> {
        let req = self.json_post("wishlists/folders", json!({"folder_name": name, "items_to_add": []}))?;
        let body = self.send(req).await?;
        if let Some(m) = body["message"].as_str() {
            return Err(WheringError::Api {
                status: 200,
                message: m.to_string(),
            });
        }
        Ok(body)
    }

    /// `createWishlistItem`: `POST wishlists/items {folders: [name], url, image_url}`.
    pub async fn create_wishlist_item(
        &self,
        folder: &str,
        shop_url: &str,
        image_url: &str,
    ) -> Result<Json, WheringError> {
        let req = self.json_post(
            "wishlists/items",
            json!({"folders": [folder], "url": shop_url, "image_url": image_url}),
        )?;
        self.send(req).await
    }

    /// `createMoodboard`: `POST moodboards {name, imageUrls: []}`.
    pub async fn create_moodboard(&self, name: &str) -> Result<Json, WheringError> {
        let req = self.json_post("moodboards", json!({"name": name, "imageUrls": []}))?;
        self.send(req).await
    }

    /// `updateMoodboard`: `PATCH moodboards/{id} {imagesToAdd: [url]}`.
    pub async fn update_moodboard(&self, id: &str, image_url: &str) -> Result<Json, WheringError> {
        let url = self.url(&format!(
            "moodboards/{}",
            path_segment(id, "a moodboard id (use list_moodboards)")?
        ))?;
        let req = self
            .http
            .patch(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(json!({"imagesToAdd": [image_url]}).to_string());
        self.send(req).await
    }

    /// `uploadSingleImage` with a file: `POST bucket/image`, multipart `resource_type` then `file`.
    /// A `Blob` appended to `FormData` is sent with the file name `blob` and the blob's type.
    /// Answers `{image_name, image_url}`; the URL is what the next call refers to.
    pub async fn upload_single_image(
        &self,
        destination: Destination,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<String, WheringError> {
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name("blob")
            .mime_str(content_type)
            .map_err(|e| WheringError::Invalid(format!("content type {content_type:?}: {e}")))?;
        let form = reqwest::multipart::Form::new()
            .text("resource_type", destination.resource_type())
            .part("file", part);
        let req = self.http.post(self.url("bucket/image")?).multipart(form);
        let body = self.send(req).await?;
        body["image_url"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| WheringError::Unexpected("bucket/image returned no image_url".into()))
    }

    /// `createPiece`: `POST piece {image_url, shop_link}`, or `{image_url}` alone when there is no
    /// shop link (see the module notes). Answers the new piece.
    pub async fn create_piece(&self, image_url: &str, shop_link: Option<&str>) -> Result<Json, WheringError> {
        let body = match shop_link {
            Some(shop) => json!({"image_url": image_url, "shop_link": shop}),
            None => json!({"image_url": image_url}),
        };
        let req = self.json_post("piece", body)?;
        self.send(req).await
    }

    /// The web app's wardrobe list (not an extension call):
    /// `GET piece?page&limit=12&userId&sort&onlyFavourite=false&detailed=true&generateMetadata=true`,
    /// then `&search` only when there is one. The web app leaves out empty filters; Whering refuses
    /// them ("colours should not be empty"). Answers `{pieces, page, end, total, ...}`.
    pub async fn list_pieces(&self, page: u32, sort: &str, search: Option<&str>) -> Result<Json, WheringError> {
        if !WARDROBE_SORTS.contains(&sort) {
            return Err(WheringError::Invalid(format!(
                "sort must be one of {}",
                WARDROBE_SORTS.join(", ")
            )));
        }
        let uid = self.uid().await?;
        let mut url = self.url("piece")?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("page", &page.to_string())
                .append_pair("limit", &WARDROBE_PAGE_SIZE.to_string())
                .append_pair("userId", &uid)
                .append_pair("sort", sort)
                .append_pair("onlyFavourite", "false")
                .append_pair("detailed", "true")
                .append_pair("generateMetadata", "true");
            if let Some(s) = search.filter(|s| !s.is_empty()) {
                q.append_pair("search", s);
            }
        }
        let body = self.send(self.http.get(url)).await?;
        if !body["pieces"].is_array() {
            return Err(WheringError::Unexpected("piece returned no `pieces` list".into()));
        }
        Ok(body)
    }

    /// The web app's single piece (not an extension call): `GET piece/{id}?userId`.
    pub async fn get_piece(&self, id: &str) -> Result<Json, WheringError> {
        let uid = self.uid().await?;
        let mut url = self.url(&format!(
            "piece/{}",
            path_segment(id, "a piece id (use list_wardrobe)")?
        ))?;
        url.query_pairs_mut().append_pair("userId", &uid);
        let body = self.send(self.http.get(url)).await?;
        if !body.is_object() {
            return Err(WheringError::Unexpected("piece/{id} returned no piece".into()));
        }
        Ok(body)
    }

    /// A piece's tags, replaced (not an extension or web app call; see the module notes):
    /// `PATCH piece/{id}?userId {attributes: [..]}`. Answers the piece.
    pub async fn set_piece_tags(&self, id: &str, tags: &[String]) -> Result<Json, WheringError> {
        let uid = self.uid().await?;
        let mut url = self.url(&format!(
            "piece/{}",
            path_segment(id, "a piece id (use list_wardrobe)")?
        ))?;
        url.query_pairs_mut().append_pair("userId", &uid);
        let req = self
            .http
            .patch(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(json!({ "attributes": tags }).to_string());
        let body = self.send(req).await?;
        if !body.is_object() {
            return Err(WheringError::Unexpected("PATCH piece/{id} returned no piece".into()));
        }
        Ok(body)
    }
}

/// An id as one path segment. The refusal names what was expected, never what was given.
fn path_segment<'a>(id: &'a str, what: &str) -> Result<&'a str, WheringError> {
    if id.is_empty() || id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(WheringError::Invalid(format!("that is not {what}")));
    }
    Ok(id)
}
