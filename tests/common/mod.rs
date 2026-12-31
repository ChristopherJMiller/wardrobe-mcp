//! Test support: an in-process fake Whering (its API, and the Firebase endpoints the extension
//! signs in through), a fake shop serving product pages and images, and a fake OIDC issuer.
//! Nothing here talks to a real server.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use base64::Engine;
use chrono::Utc;
use serde_json::{json, Value as Json};

use wardrobe_mcp::firebase::{Endpoints, Session};
use wardrobe_mcp::metrics::Metrics;
use wardrobe_mcp::whering::Whering;

pub const UID: &str = "Uid0123456789abcdefghijklmno";
pub const API_KEY: &str = "fake-api-key";
pub const GOOD_CODE: &str = "0123456789abcdef0123456789abcdef01234567";
pub const REFRESH: &str = "refresh-token-1";

// ------------------------------------------------------------ fake Whering

/// One request, as Whering saw it.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub method: String,
    /// The path below the fake's root, like `app/v1/piece`.
    pub path: String,
    pub query: Option<String>,
    pub authorization: Option<String>,
    pub content_type: Option<String>,
    pub user_agent: Option<String>,
    pub origin: Option<String>,
    /// The body as text (JSON bodies are compared byte for byte).
    pub body: String,
    /// Multipart parts in order: (name, filename, content type, text or byte count).
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub len: usize,
    pub text: Option<String>,
}

#[derive(Debug, Default)]
pub struct WState {
    pub log: Vec<Seen>,
    pub revoked: bool,
    pub issued: HashSet<String>,
    pub folders: Vec<String>,
    pub moodboards: Vec<(String, String)>,
    /// Wardrobe pieces, oldest first: those `POST piece` created and any a test added by hand.
    pub pieces: Vec<Json>,
    pub counter: usize,
    /// Fail the next non-GET API request with this status and error message.
    pub fail_next: Option<(u16, String)>,
}

#[derive(Clone)]
pub struct FakeWhering {
    pub url: String,
    pub state: Arc<Mutex<WState>>,
}

fn jwt(payload: Json) -> String {
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.fakesig",
        b.encode(br#"{"alg":"RS256","kid":"fake"}"#),
        b.encode(payload.to_string())
    )
}

fn reply(status: u16, body: Json) -> Response {
    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
}

fn parse_multipart(content_type: &str, body: &[u8]) -> Vec<Part> {
    let Some(boundary) = content_type.split("boundary=").nth(1) else {
        return Vec::new();
    };
    let boundary = boundary.trim_matches('"');
    let delim = format!("--{boundary}");
    let text = body;
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(i) = find(rest, delim.as_bytes()) {
        rest = &rest[i + delim.len()..];
        if rest.starts_with(b"--") {
            break;
        }
        let Some(h_end) = find(rest, b"\r\n\r\n") else { break };
        let headers = String::from_utf8_lossy(&rest[..h_end]).to_string();
        let after = &rest[h_end + 4..];
        let Some(b_end) = find(after, format!("\r\n{delim}").as_bytes()) else {
            break;
        };
        let data = &after[..b_end];
        let mut name = String::new();
        let mut filename = None;
        let mut ctype = None;
        for line in headers.lines() {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("content-disposition") {
                for piece in line.split(';') {
                    let piece = piece.trim();
                    if let Some(v) = piece.strip_prefix("name=") {
                        name = v.trim_matches('"').to_string();
                    }
                    if let Some(v) = piece.strip_prefix("filename=") {
                        filename = Some(v.trim_matches('"').to_string());
                    }
                }
            } else if lower.starts_with("content-type") {
                ctype = line.split_once(':').map(|(_, v)| v.trim().to_string());
            }
        }
        parts.push(Part {
            name,
            text: if filename.is_none() {
                Some(String::from_utf8_lossy(data).to_string())
            } else {
                None
            },
            filename,
            content_type: ctype,
            len: data.len(),
        });
        rest = &after[b_end + 2..];
    }
    parts
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn query_param(q: &Option<String>, key: &str) -> Option<String> {
    q.as_deref()?
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

impl FakeWhering {
    pub async fn start() -> FakeWhering {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(WState::default()));
        let app = Router::new().fallback(handle).with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeWhering {
            url: format!("http://{addr}"),
            state,
        }
    }

    pub fn endpoints(&self) -> Endpoints {
        Endpoints {
            api: url::Url::parse(&format!("{}/app/v1/", self.url)).unwrap(),
            identity_toolkit: url::Url::parse(&format!("{}/idt/v1/", self.url)).unwrap(),
            secure_token: url::Url::parse(&format!("{}/st/v1/", self.url)).unwrap(),
            api_key: API_KEY.into(),
        }
    }

    pub fn session(&self) -> Arc<Session> {
        Arc::new(Session::new(self.endpoints(), REFRESH.into()))
    }

    pub fn whering(&self) -> Whering {
        self.whering_with(Arc::new(Metrics::default()))
    }

    /// A client sharing `metrics` with the saver, as `serve` wires it.
    pub fn whering_with(&self, metrics: Arc<Metrics>) -> Whering {
        Whering::new(self.session(), metrics)
    }

    pub fn log(&self) -> Vec<Seen> {
        self.state.lock().unwrap().log.clone()
    }

    /// API requests only (not the Firebase ones).
    pub fn api_log(&self) -> Vec<Seen> {
        self.log()
            .into_iter()
            .filter(|s| s.path.starts_with("app/v1/"))
            .collect()
    }

    pub fn writes(&self) -> Vec<Seen> {
        self.api_log().into_iter().filter(|s| s.method != "GET").collect()
    }

    pub fn clear_log(&self) {
        self.state.lock().unwrap().log.clear();
    }

    pub fn count(&self, path: &str) -> usize {
        self.log().iter().filter(|s| s.path == path).count()
    }

    /// A piece added some other way (the app, the extension): this server has no record of it.
    pub fn add_piece(&self, piece: Json) {
        self.state.lock().unwrap().pieces.push(piece);
    }
}

/// A stored piece, with the fields the web app's list shows. Timestamps are milliseconds.
pub fn piece(id: &str, created_ms: i64, image_url: &str, shop_link: Json) -> Json {
    json!({
        "id": id, "created_at": created_ms, "updated_at": created_ms, "date_added": created_ms,
        "image_url": image_url, "nobg_image_url": null,
        "cropped_image_url": image_url.replace(".png", "-cropped.png"),
        "archived": false, "tax": "short-sleeved-tshirt", "brand": null, "colours": [],
        "shop_link": shop_link, "privacy": "public", "is_favorite": false,
        "size": null, "season": [], "worn_count": 0, "comments": null, "price": null,
        "care_details": null, "bg_removed": false,
    })
}

/// The pieces list, as the web app's call gets it: every filter param non-empty.
fn list_pieces(st: &WState, query: &Option<String>) -> Response {
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_deref().unwrap_or("").as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if let Some((k, _)) = pairs.iter().find(|(_, v)| v.is_empty()) {
        return reply(
            400,
            json!({"message": [format!("{k} should not be empty")], "error": "Bad Request", "statusCode": 400}),
        );
    }
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if get("userId") != Some(UID) {
        return reply(
            403,
            json!({"message": "missing permissions read:pieces for user null", "error": "Forbidden", "statusCode": 403}),
        );
    }
    let p: usize = get("page").and_then(|v| v.parse().ok()).unwrap_or(0);
    let l: usize = get("limit").and_then(|v| v.parse().ok()).unwrap_or(12);
    let mut all: Vec<Json> = st.pieces.clone();
    if let Some(s) = get("search").map(str::to_lowercase) {
        all.retain(|x| x.to_string().to_lowercase().contains(&s));
    }
    if get("sort") != Some("createdAt-asc") {
        all.reverse();
    }
    let items: Vec<Json> = all.iter().skip(p * l).take(l).cloned().collect();
    let archived = st.pieces.iter().filter(|x| x["archived"] == json!(true)).count();
    // As the real one: the tags across the whole wardrobe, sorted.
    let tags: std::collections::BTreeSet<&str> = st
        .pieces
        .iter()
        .flat_map(|x| x["attributes"].as_array().into_iter().flatten())
        .filter_map(Json::as_str)
        .collect();
    reply(
        200,
        json!({
            "archived_total": archived, "count": items.len(), "end": (p + 1) * l >= all.len(),
            "filtered_total": all.len(), "filtering_options": {"colours": [], "brands": [], "tags": tags}, "page": p,
            "pieces": items, "slots": [], "total": st.pieces.len(),
            "unarchived_total": st.pieces.len() - archived,
        }),
    )
}

async fn handle(State(state): State<Arc<Mutex<WState>>>, req: Request) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().trim_start_matches('/').to_string();
    let query = req.uri().query().map(str::to_string);
    let (authorization, content_type, user_agent, origin) = {
        let h = |name: &str| {
            req.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        (h("authorization"), h("content-type"), h("user-agent"), h("origin"))
    };
    let bytes = to_bytes(req.into_body(), 32 * 1024 * 1024).await.unwrap();
    let parts = content_type
        .as_deref()
        .filter(|c| c.starts_with("multipart/form-data"))
        .map(|c| parse_multipart(c, &bytes))
        .unwrap_or_default();
    let body = if parts.is_empty() {
        String::from_utf8_lossy(&bytes).to_string()
    } else {
        String::new()
    };
    let seen = Seen {
        method: method.clone(),
        path: path.clone(),
        query: query.clone(),
        authorization: authorization.clone(),
        content_type,
        user_agent,
        origin,
        body: body.clone(),
        parts: parts.clone(),
    };
    let mut st = state.lock().unwrap();
    st.log.push(seen);
    let json: Json = serde_json::from_str(&body).unwrap_or(Json::Null);
    let mint = |st: &mut WState| {
        st.counter += 1;
        let t = jwt(
            json!({"user_id": UID, "sub": UID, "iss": "https://securetoken.google.com/whering",
            "aud": "whering", "exp": Utc::now().timestamp() + 3600, "n": st.counter}),
        );
        st.issued.insert(t.clone());
        t
    };

    // Firebase.
    if path == "idt/v1/accounts:signInWithCustomToken" {
        if query_param(&query, "key").as_deref() != Some(API_KEY) || json["token"] != json!("custom-token-1") {
            return reply(400, json!({"error": {"code": 400, "message": "INVALID_CUSTOM_TOKEN"}}));
        }
        // As the real one: no localId.
        let id = mint(&mut st);
        return reply(
            200,
            json!({"kind": "identitytoolkit#VerifyCustomTokenResponse",
            "idToken": id, "refreshToken": REFRESH, "expiresIn": "3600", "isNewUser": false}),
        );
    }
    if path == "st/v1/token" {
        let form: BTreeMap<String, String> = body
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if query_param(&query, "key").as_deref() != Some(API_KEY)
            || form.get("grant_type").map(String::as_str) != Some("refresh_token")
        {
            return reply(400, json!({"error": {"code": 400, "message": "INVALID_GRANT_TYPE"}}));
        }
        if st.revoked || form.get("refresh_token").map(String::as_str) != Some(REFRESH) {
            return reply(400, json!({"error": {"code": 400, "message": "TOKEN_EXPIRED"}}));
        }
        let id = mint(&mut st);
        return reply(
            200,
            json!({"access_token": id, "expires_in": "3600", "token_type": "Bearer",
            "refresh_token": REFRESH, "id_token": id, "user_id": UID, "project_id": "1"}),
        );
    }

    // Whering.
    let Some(api) = path.strip_prefix("app/v1/") else {
        return reply(404, json!({"error": "Not Found"}));
    };
    if api == "auth/exchange-auth-code" && method == "POST" {
        return if json["auth_code"] == json!(GOOD_CODE) {
            reply(201, json!({"id_token": "custom-token-1"}))
        } else {
            reply(400, json!({"error": "Invalid or expired auth code"}))
        };
    }
    let token = authorization.as_deref().and_then(|a| a.strip_prefix("Bearer "));
    if !token.is_some_and(|t| st.issued.contains(t)) {
        return reply(401, json!({"error": "Unauthorized"}));
    }
    if method != "GET" {
        if let Some((status, msg)) = st.fail_next.take() {
            return reply(status, json!({"error": msg}));
        }
    }
    let page = |q: &Option<String>| -> Result<(usize, usize), Response> {
        if query_param(q, "userId").as_deref() != Some(UID) {
            return Err(reply(
                403,
                json!({"message": "missing permissions read:moodboards for user null", "error": "Forbidden", "statusCode": 403}),
            ));
        }
        let p = query_param(q, "page").and_then(|v| v.parse().ok()).unwrap_or(0);
        let l = query_param(q, "limit").and_then(|v| v.parse().ok()).unwrap_or(10);
        Ok((p, l))
    };
    st.counter += 1;
    let n = st.counter;
    match (method.as_str(), api) {
        ("GET", u) if u.starts_with("users/") => {
            if &u["users/".len()..] == UID {
                reply(200, json!({"first_name": "Tess", "id": "profile-1"}))
            } else {
                reply(200, json!({"first_name": "Null", "id": "null"}))
            }
        }
        ("GET", "wishlists/folders") => match page(&query) {
            Err(r) => r,
            Ok((p, l)) => {
                let all: Vec<Json> = st.folders.iter().map(|f| json!({"name": f})).collect();
                let items: Vec<Json> = all.iter().skip(p * l).take(l).cloned().collect();
                let end = (p + 1) * l >= all.len();
                reply(
                    200,
                    json!({"count": items.len(), "total": all.len(), "page": p, "end": end, "folders": items}),
                )
            }
        },
        ("GET", "moodboards") => match page(&query) {
            Err(r) => r,
            Ok((p, l)) => {
                let all: Vec<Json> = st.moodboards.iter().map(|(i, m)| json!({"id": i, "name": m})).collect();
                let items: Vec<Json> = all.iter().skip(p * l).take(l).cloned().collect();
                let end = (p + 1) * l >= all.len();
                reply(
                    200,
                    json!({"moodboards": items, "count": items.len(), "total": all.len(), "page": p, "end": end}),
                )
            }
        },
        ("POST", "wishlists/folders") => {
            let name = json["folder_name"].as_str().unwrap_or_default().to_string();
            st.folders.push(name.clone());
            reply(201, json!({"id": format!("f{n}"), "name": name}))
        }
        ("POST", "wishlists/items") => reply(201, json!({"id": format!("w{n}")})),
        ("POST", "moodboards") => {
            let name = json["name"].as_str().unwrap_or_default().to_string();
            let id = format!("m{n}");
            st.moodboards.push((id.clone(), name.clone()));
            reply(201, json!({"id": id, "name": name}))
        }
        ("PATCH", m) if m.starts_with("moodboards/") => {
            let id = &m["moodboards/".len()..];
            if st.moodboards.iter().any(|(i, _)| i == id) {
                reply(200, json!({"id": id}))
            } else {
                reply(404, json!({"error": "Moodboard not found"}))
            }
        }
        ("POST", "bucket/image") => {
            let names: Vec<&str> = parts.iter().map(|p| p.name.as_str()).collect();
            if names != ["resource_type", "file"] {
                return reply(400, json!({"error": format!("unexpected parts {names:?}")}));
            }
            reply(
                201,
                json!({"image_name": format!("img{n}.png"), "image_url": format!("https://firebasestorage.example/o/img{n}.png")}),
            )
        }
        ("POST", "piece") => {
            if !json["image_url"].is_string() {
                return reply(400, json!({"error": "image_url must be a string"}));
            }
            // As the real one: without a shop_link key, the piece's is null.
            let id = format!("p{n}");
            let image_url = json["image_url"].as_str().unwrap_or_default().to_string();
            let created = Utc::now().timestamp_millis() + n as i64;
            st.pieces.push(piece(
                &id,
                created,
                &image_url,
                json.get("shop_link").cloned().unwrap_or(Json::Null),
            ));
            reply(
                201,
                json!({"id": id, "image_url": json["image_url"], "shop_link": json.get("shop_link").cloned().unwrap_or(Json::Null),
                    "privacy": "public", "bg_removed": false}),
            )
        }
        ("GET", "piece") => list_pieces(&st, &query),
        // As the real one (tried 2026-12-30): `attributes` replaces the piece's tags, fields it does not take
        // (styles among them) are dropped, and the piece comes back.
        ("PATCH", p) if p.starts_with("piece/") => {
            if query_param(&query, "userId").as_deref() != Some(UID) {
                return reply(
                    403,
                    json!({"message": "Forbidden", "error": "Forbidden", "statusCode": 403}),
                );
            }
            let id = &p["piece/".len()..];
            if let Some(a) = json.get("attributes") {
                if !a.as_array().is_some_and(|a| a.iter().all(Json::is_string)) {
                    return reply(
                        400,
                        json!({"message": ["each value in attributes must be a string"], "error": "Bad Request", "statusCode": 400}),
                    );
                }
            }
            let now = Utc::now().timestamp_millis();
            match st.pieces.iter_mut().find(|x| x["id"] == json!(id)) {
                Some(x) => {
                    if let Some(a) = json.get("attributes") {
                        x["attributes"] = a.clone();
                    }
                    x["updated_at"] = json!(now);
                    reply(200, x.clone())
                }
                None => reply(
                    404,
                    json!({"message": format!("Piece with id {id} not found"), "error": "Not Found", "statusCode": 404}),
                ),
            }
        }
        ("GET", p) if p.starts_with("piece/") => {
            if query_param(&query, "userId").as_deref() != Some(UID) || query.as_deref().unwrap_or("").contains('&') {
                return reply(
                    403,
                    json!({"message": "Forbidden", "error": "Forbidden", "statusCode": 403}),
                );
            }
            let id = &p["piece/".len()..];
            match st.pieces.iter().find(|x| x["id"] == json!(id)) {
                Some(x) => reply(200, x.clone()),
                None => reply(
                    404,
                    json!({"message": "Piece not found", "error": "Not Found", "statusCode": 404}),
                ),
            }
        }
        _ => reply(
            404,
            json!({"message": format!("Cannot {method} /app/v1/{api}"), "error": "Not Found"}),
        ),
    }
}

// ------------------------------------------------------------ fake shop

/// A PNG header: enough for the size check. `tag` makes each image's bytes differ.
pub fn png(width: u32, height: u32, tag: &str) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    v.extend(width.to_be_bytes());
    v.extend(height.to_be_bytes());
    v.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    v.extend(tag.as_bytes());
    v
}

/// A JPEG's start and frame header (SOF0); `tag` makes each one's bytes differ.
pub fn jpeg(width: u16, height: u16, tag: &str) -> Vec<u8> {
    let mut v = vec![0xff, 0xd8, 0xff, 0xe0, 0, 16];
    v.extend(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    v.extend([0xff, 0xc0, 0, 17, 8]);
    v.extend(height.to_be_bytes());
    v.extend(width.to_be_bytes());
    v.extend([3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    v.extend(tag.as_bytes());
    v
}

pub fn gif(width: u16, height: u16) -> Vec<u8> {
    let mut v = b"GIF89a".to_vec();
    v.extend(width.to_le_bytes());
    v.extend(height.to_le_bytes());
    v.extend([0, 0, 0]);
    v
}

pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Whether `haystack` holds any 40-character stretch of `secret`.
pub fn shares_40_chars(haystack: &str, secret: &str) -> bool {
    let h = haystack.as_bytes();
    if h.len() < 40 {
        return false;
    }
    let windows: HashSet<&[u8]> = h.windows(40).collect();
    secret.as_bytes().windows(40).any(|w| windows.contains(w))
}

/// One request to the shop: (path, Accept, User-Agent).
pub type Hit = (String, Option<String>, Option<String>);

/// Files the shop serves, by name: (content type, bytes).
pub type Files = Arc<Mutex<BTreeMap<String, (String, Vec<u8>)>>>;

/// The signature a fake file URL carries, as OpenAI's signed download URLs do.
pub const FILE_SIG: &str = "sig=SIGNED-download-token-0123456789";

#[derive(Clone)]
pub struct FakeShop {
    pub url: String,
    pub hits: Arc<Mutex<Vec<Hit>>>,
    /// What `/files/<name>` serves.
    pub files: Files,
}

impl FakeShop {
    /// Serves `/img/<W>x<H>-<tag>.png`, `/img/logo.svg`, `/img/page.html`, `/p/tee` (a product
    /// page), `/blocked` (403), `/check` (a bot check), and `/files/<name>?<FILE_SIG>` (a file's
    /// signed download URL; without the signature, 403). Anything else is a 404.
    pub async fn start() -> FakeShop {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let hits = Arc::new(Mutex::new(Vec::new()));
        let files: Files = Arc::default();
        let h = hits.clone();
        let f = files.clone();
        let app = Router::new().fallback(move |req: Request| {
            let h = h.clone();
            let f = f.clone();
            async move {
                let path = req.uri().path().to_string();
                let header = |n: &str| req.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
                h.lock()
                    .unwrap()
                    .push((path.clone(), header("accept"), header("user-agent")));
                if let Some(name) = path.strip_prefix("/files/") {
                    if req.uri().query() != Some(FILE_SIG) {
                        return (StatusCode::FORBIDDEN, "bad signature").into_response();
                    }
                    return match f.lock().unwrap().get(name) {
                        Some((ct, bytes)) => {
                            ([(axum::http::header::CONTENT_TYPE, ct.clone())], bytes.clone()).into_response()
                        }
                        None => (StatusCode::NOT_FOUND, "no").into_response(),
                    };
                }
                shop(&path)
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeShop { url, hits, files }
    }

    pub fn img(&self, w: u32, h: u32, tag: &str) -> String {
        format!("{}/img/{w}x{h}-{tag}.png", self.url)
    }

    pub fn page(&self) -> String {
        format!("{}/p/tee?c=white", self.url)
    }

    /// Serve `bytes` as `content_type` and return the file object ChatGPT would pass for it.
    pub fn file(&self, name: &str, content_type: &str, bytes: Vec<u8>) -> Json {
        self.files
            .lock()
            .unwrap()
            .insert(name.to_string(), (content_type.to_string(), bytes));
        json!({
            "download_url": format!("{}/files/{name}?{FILE_SIG}", self.url),
            "file_id": format!("file_{name}"),
            "mime_type": content_type,
            "file_name": name,
        })
    }
}

fn shop(path: &str) -> Response {
    let typed = |ct: &str, body: Vec<u8>| ([(axum::http::header::CONTENT_TYPE, ct.to_string())], body).into_response();
    if let Some(file) = path.strip_prefix("/img/") {
        if file == "logo.svg" {
            return typed("image/svg+xml", b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec());
        }
        if file == "page.html" {
            return typed("text/html", b"<html>not an image</html>".to_vec());
        }
        let dims = file.split('-').next().unwrap_or("");
        if let Some((w, h)) = dims.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                return typed("image/png", png(w, h, file));
            }
        }
    }
    match path {
        "/p/tee" => typed(
            "text/html; charset=utf-8",
            br#"<html><head><title>Crew Tee</title>
            <meta property="og:image" content="/img/800x1066-og.png">
            <script type="application/ld+json">{"@type":"Product","name":"Crew Tee","image":["/img/600x800-ld.png"]}</script>
            </head><body><img src="/img/600x800-ld.png" width="600"><img src="/icon.png" width="24" height="24"></body></html>"#
                .to_vec(),
        ),
        "/blocked" => (StatusCode::FORBIDDEN, "Forbidden").into_response(),
        "/check" => typed("text/html", b"<html><body>Please verify you are human (captcha)</body></html>".to_vec()),
        _ => (StatusCode::NOT_FOUND, "no").into_response(),
    }
}

// ------------------------------------------------------------ fake issuer

pub struct TestKey {
    pub kid: String,
    pub der: Vec<u8>,
    pub n: String,
    pub e: String,
}

fn make_key(kid: &str) -> TestKey {
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::traits::PublicKeyParts;
    use rsa::Generate;
    let key = rsa::PrivateKey::generate();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    TestKey {
        kid: kid.to_string(),
        der: key.to_pkcs1_der().unwrap().as_bytes().to_vec(),
        n: b64.encode(key.n_bytes()),
        e: b64.encode(key.e_bytes()),
    }
}

/// Keys are slow to make, so each test binary makes three once.
pub fn keys() -> &'static [TestKey; 3] {
    static KEYS: OnceLock<[TestKey; 3]> = OnceLock::new();
    KEYS.get_or_init(|| [make_key("k1"), make_key("k2"), make_key("k3")])
}

#[derive(Clone)]
pub struct FakeIssuer {
    pub url: String,
    /// Which of [`keys`] the JWKS currently publishes.
    pub published: Arc<Mutex<Vec<usize>>>,
    pub jwks_hits: Arc<AtomicUsize>,
}

impl FakeIssuer {
    pub async fn start() -> FakeIssuer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}");
        let published = Arc::new(Mutex::new(vec![0usize]));
        let hits = Arc::new(AtomicUsize::new(0));
        let disc_url = url.clone();
        let pubs = published.clone();
        let h = hits.clone();
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let u = disc_url.clone();
                    async move { axum::Json(json!({"issuer": u, "jwks_uri": format!("{u}/keys")})) }
                }),
            )
            .route(
                "/keys",
                get(move || {
                    let pubs = pubs.clone();
                    let h = h.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        let ks: Vec<serde_json::Value> = pubs
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|i| {
                                let k = &keys()[*i];
                                json!({"kty": "RSA", "use": "sig", "alg": "RS256", "kid": k.kid, "n": k.n, "e": k.e})
                            })
                            .collect();
                        axum::Json(json!({ "keys": ks }))
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        FakeIssuer {
            url,
            published,
            jwks_hits: hits,
        }
    }

    pub fn publish(&self, which: &[usize]) {
        *self.published.lock().unwrap() = which.to_vec();
    }

    /// Standard claims for `email` and audience `aud`, valid for an hour.
    pub fn claims(&self, email: &str, aud: serde_json::Value) -> serde_json::Value {
        let now = Utc::now().timestamp();
        json!({
            "iss": self.url,
            "sub": "user-1",
            "aud": aud,
            "exp": now + 3600,
            "iat": now,
            "email": email,
            "email_verified": true,
        })
    }

    /// Sign with key `which` (index into [`keys`]).
    pub fn sign(&self, which: usize, claims: &serde_json::Value) -> String {
        let k = &keys()[which];
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some(k.kid.clone());
        jsonwebtoken::encode(&header, claims, &jsonwebtoken::EncodingKey::from_rsa_der(&k.der)).unwrap()
    }

    pub fn token(&self, email: &str, aud: &str) -> String {
        self.sign(0, &self.claims(email, json!(aud)))
    }
}

/// An image header followed by `n` bytes of noise, so its base64 is long and unrepetitive.
pub fn noisy(mut header: Vec<u8>, n: usize) -> Vec<u8> {
    // xorshift, seeded from the header (FNV-1a), so each image's noise differs.
    let mut x: u32 = header
        .iter()
        .fold(2_166_136_261u32, |h, b| (h ^ u32::from(*b)).wrapping_mul(16_777_619))
        | 1;
    for _ in 0..n {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        header.push((x >> 24) as u8);
    }
    header
}
