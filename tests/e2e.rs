//! The server over HTTP, as an MCP client sees it.

mod common;

use std::io::Write;
use std::sync::Arc;

use common::*;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wardrobe_mcp::auth::{AllowList, Verifier};
use wardrobe_mcp::config::DEFAULT_MAX_REQUEST_BYTES;
use wardrobe_mcp::images::ImageFetcher;
use wardrobe_mcp::ledger::Ledger;
use wardrobe_mcp::metrics::Metrics;
use wardrobe_mcp::overlay::Overlay;
use wardrobe_mcp::product::PageReader;
use wardrobe_mcp::saver::{Limits, Saver};
use wardrobe_mcp::server::App;

const CLIENT: &str = "chatgpt-wardrobe";
const OWNER: &str = "owner@example.com";
const V: &str = "2025-06-18";

struct Running {
    url: String,
    iss: FakeIssuer,
    w: FakeWhering,
    shop: FakeShop,
    _emails: tempfile::NamedTempFile,
    dir: tempfile::TempDir,
}

async fn start() -> Running {
    start_with(DEFAULT_MAX_REQUEST_BYTES).await
}

async fn start_with(max_request_bytes: usize) -> Running {
    let iss = FakeIssuer::start().await;
    let w = FakeWhering::start().await;
    let shop = FakeShop::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut emails = tempfile::NamedTempFile::new().unwrap();
    emails.write_all(format!("{OWNER}\n").as_bytes()).unwrap();
    let verifier =
        Arc::new(Verifier::new(&iss.url, CLIENT, AllowList::load(emails.path().to_path_buf()).unwrap()).unwrap());
    let metrics = Arc::new(Metrics::default());
    let saver = Saver::new(
        w.whering_with(metrics.clone()),
        ImageFetcher::for_tests(),
        Ledger::open(dir.path()).unwrap(),
        Limits {
            min_gap: std::time::Duration::from_millis(10),
            ..Limits::default()
        },
        metrics,
    );
    let app = Arc::new(App {
        saver,
        pages: PageReader::for_tests(),
        overlay: Overlay::open(dir.path()).unwrap(),
        wardrobe: Default::default(),
        edits: Default::default(),
    });
    let router = wardrobe_mcp::http::router(app, verifier, &[], max_request_bytes, CancellationToken::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Running {
        url: format!("http://{addr}"),
        iss,
        w,
        shop,
        _emails: emails,
        dir,
    }
}

async fn rpc(r: &Running, token: Option<&str>, body: Value) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{}/mcp", r.url))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", V)
        .json(&body);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

fn call(name: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": name, "arguments": args}})
}

fn structured(resp: &Value) -> &Value {
    let r = &resp["result"];
    assert_ne!(r["isError"], json!(true), "tool error: {resp}");
    &r["structuredContent"]
}

async fn initialize(r: &Running, token: &str) {
    let (status, body) = rpc(
        r,
        Some(token),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": V, "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}
        }}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["serverInfo"]["name"], json!("wardrobe-mcp"));
}

#[tokio::test]
async fn health_and_metrics_need_no_token_but_mcp_does() {
    let r = start().await;
    assert_eq!(reqwest::get(format!("{}/healthz", r.url)).await.unwrap().status(), 200);
    let m = reqwest::get(format!("{}/metrics", r.url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(m.contains("wardrobe_items_total"), "{m}");
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
    assert_eq!(rpc(&r, None, list.clone()).await.0, 401);
    assert_eq!(rpc(&r, Some("garbage"), list.clone()).await.0, 401);
    let stranger = r.iss.token("stranger@example.com", CLIENT);
    assert_eq!(rpc(&r, Some(&stranger), list.clone()).await.0, 401);
    let other_client = r.iss.token(OWNER, "chatgpt-vault");
    assert_eq!(rpc(&r, Some(&other_client), list).await.0, 401);
    assert!(r.w.log().is_empty());
}

#[tokio::test]
async fn tools_and_their_annotations() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let (status, list) = rpc(
        &r,
        Some(&t),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(status, 200, "{list}");
    let tools = list["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "add_to_moodboard",
            "create_moodboard",
            "create_outfit",
            "create_wishlist_folder",
            "delete_outfit",
            "find_product_images",
            "find_saved",
            "get_wardrobe_piece",
            "get_wardrobe_taxonomy",
            "list_moodboards",
            "list_outfits",
            "list_wardrobe",
            "list_wishlist_folders",
            "save_to_wardrobe",
            "save_to_wishlist",
            "set_piece_metadata",
            "update_wardrobe_items",
            "whering_status",
        ]
    );
    // Outfits are this server's alone: no Whering call. Deleting one, and removing Whering tags, are the destructive tools.
    let local = ["list_outfits", "delete_outfit"];
    let savers = ["save_to_wardrobe", "save_to_wishlist", "add_to_moodboard"];
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let read_only = [
            "whering_status",
            "find_product_images",
            "list_moodboards",
            "list_wishlist_folders",
            "list_wardrobe",
            "get_wardrobe_piece",
            "find_saved",
            "get_wardrobe_taxonomy",
            "list_outfits",
        ]
        .contains(&name);
        assert_eq!(tool["annotations"]["readOnlyHint"], json!(read_only), "{tool}");
        assert_eq!(
            tool["annotations"]["openWorldHint"],
            json!(!local.contains(&name)),
            "{tool}"
        );
        if !read_only {
            assert_eq!(
                tool["annotations"]["destructiveHint"],
                json!(name == "delete_outfit" || name == "update_wardrobe_items"),
                "{tool}"
            );
        }
        if !savers.contains(&name) {
            assert!(tool.get("_meta").is_none(), "{tool}");
            continue;
        }

        // ChatGPT passes attached files in image_files: a top-level array of file objects.
        assert_eq!(tool["_meta"], json!({"openai/fileParams": ["image_files"]}), "{tool}");
        let schema = &tool["inputSchema"];
        let files = &schema["properties"]["image_files"];
        assert_eq!(files["type"], json!("array"), "{schema}");
        let item = &files["items"];
        let file = match item["$ref"].as_str() {
            Some(r) => &schema["$defs"][r.trim_start_matches("#/$defs/")],
            None => item,
        };
        assert_eq!(
            file,
            &json!({
                "type": "object",
                "description": "A file the user attached, as ChatGPT passes it.",
                "properties": {
                    "download_url": {"type": "string", "description": "A temporary URL to download the file from."},
                    "file_id": {"type": "string"},
                    "mime_type": {"type": "string"},
                    "file_name": {"type": "string"},
                },
                "required": ["download_url", "file_id"],
            }),
            "{schema}"
        );
        assert!(!schema["required"].as_array().unwrap().contains(&json!("image_files")));
        // Each item takes one of three sources.
        let item_ref = schema["properties"]["items"]["items"]["$ref"].as_str().unwrap();
        let item_schema = &schema["$defs"][item_ref.trim_start_matches("#/$defs/")];
        for k in ["image_url", "image_base64", "image_file", "external_id", "sha256"] {
            assert!(
                item_schema["properties"].get(k).is_some(),
                "{name}: {k} in {item_schema}"
            );
        }
        // image_file is an index or a name, as one plain type list, and says it is not a path.
        let file_ref = &item_schema["properties"]["image_file"];
        assert_eq!(file_ref["type"], json!(["integer", "string", "null"]), "{file_ref}");
        assert_eq!(file_ref["minimum"], json!(0), "{file_ref}");
        assert!(
            file_ref.get("anyOf").is_none() && file_ref.get("$ref").is_none(),
            "{file_ref}"
        );
        let says = |v: &Value| v.as_str().unwrap().to_string();
        assert!(says(&file_ref["description"]).contains("Not a path"), "{file_ref}");
        assert!(says(&tool["description"]).contains("never a path"), "{tool}");
        assert!(says(&tool["description"]).contains("sha256"), "{tool}");
        assert!(
            says(&item_schema["properties"]["image_base64"]["description"]).contains("sha256"),
            "{item_schema}"
        );
        let sha = &item_schema["properties"]["sha256"];
        assert_eq!(sha["type"], json!(["string", "null"]), "{sha}");
        // The wardrobe needs no shop link; a wishlist does.
        let required = item_schema["required"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            required.contains(&json!("shop_link")),
            name == "save_to_wishlist",
            "{item_schema}"
        );
    }
}

#[tokio::test]
async fn status_find_and_save_through_mcp() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;

    let (_, resp) = rpc(&r, Some(&t), call("whering_status", json!({}))).await;
    let s = structured(&resp);
    assert_eq!(s["linked"], json!(true));
    assert_eq!(s["first_name"], json!("Tess"));
    assert_eq!(s["saves"]["per_day"], json!(150));
    assert_eq!(s["matches_extension_version"], json!("3.0.5"));

    let (_, resp) = rpc(&r, Some(&t), call("find_product_images", json!({"url": r.shop.page()}))).await;
    let page = structured(&resp).clone();
    assert_eq!(page["title"], json!("Crew Tee"));
    assert_eq!(page["shop_link"], json!(r.shop.page()));
    let first = page["images"][0]["image_url"].as_str().unwrap().to_string();
    assert!(first.ends_with("/img/800x1066-og.png"), "{page}");

    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("find_product_images", json!({"url": format!("{}/blocked", r.shop.url)})),
    )
    .await;
    assert!(structured(&resp)["blocked"].as_str().unwrap().contains("403"));

    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "save_to_wardrobe",
            json!({"items": [{"image_url": first, "shop_link": r.shop.page()}]}),
        ),
    )
    .await;
    let out = structured(&resp);
    assert_eq!(out["results"][0]["status"], json!("saved"), "{out}");
    assert_eq!(out["counts"]["saved"], json!(1));
    assert_eq!(r.w.writes().len(), 2);

    let (_, resp) = rpc(&r, Some(&t), call("create_moodboard", json!({"name": "Fits"}))).await;
    let id = structured(&resp)["created"]["id"].as_str().unwrap().to_string();
    let (_, resp) = rpc(&r, Some(&t), call("list_moodboards", json!({}))).await;
    assert_eq!(structured(&resp)["moodboards"][0]["id"], json!(id));

    // A wrong moodboard id is reported per item, not as a crash.
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "add_to_moodboard",
            json!({"moodboard_id": "nope", "image_urls": [r.shop.img(300, 300, "z")]}),
        ),
    )
    .await;
    assert_eq!(structured(&resp)["results"][0]["status"], json!("failed"));
}

#[tokio::test]
async fn status_reports_a_broken_link() {
    let r = start().await;
    r.w.state.lock().unwrap().revoked = true;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let (_, resp) = rpc(&r, Some(&t), call("whering_status", json!({}))).await;
    let s = structured(&resp);
    assert_eq!(s["linked"], json!(false));
    assert!(s["problem"].as_str().unwrap().contains("link again"), "{s}");
    let m = reqwest::get(format!("{}/metrics", r.url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(m.contains("wardrobe_link_ok 0"), "{m}");
}

#[tokio::test]
async fn a_save_on_a_broken_link_shows_in_metrics() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let metrics = || async {
        reqwest::get(format!("{}/metrics", r.url))
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    };
    let item = |tag: &str| json!({"items": [{"image_url": r.shop.img(400, 400, tag), "shop_link": r.shop.page()}]});

    let (_, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", item("a"))).await;
    assert_eq!(structured(&resp)["results"][0]["status"], json!("saved"));
    let m = metrics().await;
    assert!(m.contains("wardrobe_link_ok 1"), "{m}");
    assert!(m.contains("wardrobe_whering_responses_total{class=\"ok\"} 2"), "{m}");

    // Revoked between calls, with no status check in between. The cached ID token is refused (401,
    // counted as `auth`), which drops it; the next save refreshes, is refused, and the gauge shows it.
    r.w.state.lock().unwrap().revoked = true;
    r.w.state.lock().unwrap().issued.clear();
    let (_, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", item("b"))).await;
    assert_eq!(structured(&resp)["results"][0]["status"], json!("failed"));
    let m = metrics().await;
    assert!(m.contains("wardrobe_whering_responses_total{class=\"auth\"} 1"), "{m}");
    assert!(m.contains("wardrobe_link_ok 1"), "{m}");
    let (_, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", item("c"))).await;
    assert_eq!(structured(&resp)["results"][0]["status"], json!("failed"));
    let m = metrics().await;
    assert!(m.contains("wardrobe_link_ok 0"), "{m}");
}

fn ledger_text(r: &Running) -> String {
    std::fs::read_to_string(r.dir.path().join("ledger.jsonl")).unwrap()
}

/// A tool error's text.
fn tool_error(resp: &Value) -> String {
    assert_eq!(resp["result"]["isError"], json!(true), "{resp}");
    resp["result"]["content"][0]["text"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn base64_and_attached_files_are_never_said_back() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let good = b64(&noisy(png(400, 533, "good"), 4000));
    let gif_data = b64(&noisy(gif(400, 400), 4000));
    let small = b64(&noisy(png(120, 900, "small"), 4000));
    let garbled = format!("{}!{}", &good[..2000], &good[2000..]);
    let file = r
        .shop
        .file("IMG_2041.jpg", "image/png", noisy(jpeg(1600, 1200, "f"), 4000));
    let args = json!({
        "items": [
            {"image_base64": good, "external_id": "WRD-0042"},
            {"image_base64": format!("data:image/png;base64,{gif_data}")},
            {"image_base64": small},
            {"image_base64": garbled},
            {"image_file": 0, "shop_link": r.shop.page()},
            {"image_file": 1},
        ],
        "image_files": [file],
    });
    let (status, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", args)).await;
    assert_eq!(status, 200);
    let out = structured(&resp);
    let statuses: Vec<&str> = out["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["status"].as_str().unwrap())
        .collect();
    assert_eq!(
        statuses,
        ["saved", "skipped", "skipped", "skipped", "saved", "skipped"],
        "{out}"
    );
    let first = &out["results"][0];
    assert_eq!(first["source"], json!("base64"));
    assert_eq!(first["external_id"], json!("WRD-0042"));
    assert!(first["id"].as_str().is_some_and(|id| id.starts_with('p')), "{first}");
    assert_eq!(first["image"]["content_type"], json!("image/png"));
    assert_eq!(
        (first["image"]["width"].clone(), first["image"]["height"].clone()),
        (json!(400), json!(533))
    );
    assert_eq!(first["image"]["sha256"].as_str().unwrap().len(), 64);
    assert!(first["image"]["bytes"].as_u64().unwrap() > 4000);
    let from_file = &out["results"][4];
    assert_eq!(from_file["source"], json!("file"));
    assert_eq!(
        from_file["file"],
        json!({"index": 0, "file_id": "file_IMG_2041.jpg", "file_name": "IMG_2041.jpg"})
    );
    assert_eq!(from_file["image"]["content_type"], json!("image/jpeg"));
    assert!(from_file["id"].is_string());
    assert!(out["results"][5]["reason"].as_str().unwrap().contains("out of range"));

    // The whole answer, every reason included, holds no stretch of the data or the signed URL.
    let said = resp.to_string();
    for data in [&good, &gif_data, &small, &garbled] {
        assert!(!shares_40_chars(&said, data));
        assert!(!shares_40_chars(&ledger_text(&r), data));
    }
    assert!(!said.contains(FILE_SIG) && !said.contains("/files/"), "{said}");
    assert!(!ledger_text(&r).contains(FILE_SIG));
}

fn statuses_of(out: &Value) -> Vec<&str> {
    out["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["status"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn image_file_by_name_and_its_mistakes_item_by_item() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let file = r
        .shop
        .file("IMG_2041.jpg", "image/jpeg", noisy(jpeg(1600, 1200, "f"), 2000));
    let args = json!({
        "items": [
            {"image_file": "IMG_2041.jpg"},
            {"image_file": "file_IMG_2041.jpg"},
            {"image_file": 0},
            {"image_file": -1},
            {"image_file": 1.5},
            {"image_file": {"path": "/mnt/data/IMG_2041.jpg"}},
            {"image_file": "/mnt/data/IMG_2041.jpg"},
            {"image_file": null, "image_url": r.shop.img(400, 400, "n")},
        ],
        "image_files": [file],
        "dry_run": true,
    });
    // One call, not a failed one: each mistake is its item's.
    let (status, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", args)).await;
    assert_eq!(status, 200);
    let out = structured(&resp);
    assert_eq!(
        statuses_of(out),
        [
            "would_save",
            "would_save",
            "would_save",
            "skipped",
            "skipped",
            "skipped",
            "skipped",
            "would_save"
        ],
        "{out}"
    );
    for i in 0..3 {
        assert_eq!(
            out["results"][i]["file"],
            json!({"index": 0, "file_id": "file_IMG_2041.jpg", "file_name": "IMG_2041.jpg"})
        );
    }
    let why = |i: usize| out["results"][i]["reason"].as_str().unwrap().to_string();
    assert!(why(3).starts_with("image_file is -1, a negative number."), "{}", why(3));
    assert!(why(4).starts_with("image_file is 1.5, a decimal number."), "{}", why(4));
    assert!(why(5).starts_with("image_file is an object."), "{}", why(5));
    assert!(why(6).contains("is a path or a local file"), "{}", why(6));
    for i in 3..7 {
        assert!(
            why(i).contains("the server cannot read files on the assistant's side")
                && why(i).contains(r#"image_files has 1 file: 0 "IMG_2041.jpg"."#),
            "{}",
            why(i)
        );
        assert_eq!(out["results"][i]["source"], json!("file"));
    }
    // null is no image_file at all.
    assert_eq!(out["results"][7]["source"], json!("url"));
    assert!(r.w.api_log().is_empty());
}

#[tokio::test]
async fn a_sha256_mismatch_saves_nothing_and_says_back_no_data() {
    use sha2::{Digest, Sha256};
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let img = noisy(png(400, 533, "e2e"), 4000);
    let sha = hex::encode(Sha256::digest(&img));
    let data = b64(&img);
    let mut chars = data.clone().into_bytes();
    chars[3000] = if chars[3000] == b'z' { b'y' } else { b'z' };
    let altered = String::from_utf8(chars).unwrap();
    for dry_run in [true, false] {
        let args = json!({
            "items": [
                {"image_base64": altered, "sha256": sha},
                {"image_base64": data, "sha256": sha.to_uppercase()},
                {"image_base64": data, "sha256": "not a hash"},
            ],
            "dry_run": dry_run,
        });
        let (_, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", args)).await;
        let out = structured(&resp);
        let ok = if dry_run { "would_save" } else { "saved" };
        assert_eq!(statuses_of(out), ["skipped", ok, "skipped"], "{out}");
        let why = out["results"][0]["reason"].as_str().unwrap();
        assert!(
            why.starts_with(&format!("the bytes received don't match sha256: {sha} given vs ")),
            "{why}"
        );
        assert!(why.contains("a base64 copy was probably altered"), "{why}");
        assert_eq!(out["results"][1]["image"]["sha256"], json!(sha));
        assert!(out["results"][2]["reason"]
            .as_str()
            .unwrap()
            .starts_with("sha256 must be"));
        let said = resp.to_string();
        assert!(!shares_40_chars(&said, &data) && !shares_40_chars(&said, &altered));
    }
    assert_eq!(r.w.writes().len(), 2);
    let kept = ledger_text(&r);
    assert_eq!(kept.lines().count(), 1);
    assert!(kept.contains(&format!(r#""sha256":"{sha}""#)), "{kept}");
}

#[tokio::test]
async fn a_request_well_over_4_mib_is_accepted() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    // Over 9 MiB of JSON: two images of 3.6 MB, as base64.
    let items: Vec<Value> = ["a", "b"]
        .iter()
        .map(|tag| json!({"image_base64": b64(&noisy(png(3000, 4000, tag), 3_600_000))}))
        .collect();
    let args = json!({"items": items, "dry_run": true});
    assert!(args.to_string().len() > 9 * 1024 * 1024);
    let (status, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", args)).await;
    assert_eq!(status, 200, "{resp}");
    let out = structured(&resp);
    assert_eq!(out["counts"]["would_save"], json!(2), "{out}");
    assert!(r.w.writes().is_empty());

    // The limit is the configured one. Just over 1 MiB to a server set to 1 MiB is refused: 413,
    // or the connection closed, when the client is still sending as the refusal goes out.
    let small = start_with(1024 * 1024).await;
    let t = small.iss.token(OWNER, CLIENT);
    initialize(&small, &t).await;
    let args = json!({"items": [{"image_base64": b64(&noisy(png(800, 800, "c"), 850_000))}], "dry_run": true});
    let sent = reqwest::Client::new()
        .post(format!("{}/mcp", small.url))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", V)
        .bearer_auth(&t)
        .json(&call("save_to_wardrobe", args))
        .send()
        .await;
    match sent {
        Ok(resp) => assert_eq!(resp.status().as_u16(), 413),
        Err(e) => assert!(!e.is_timeout(), "{e}"),
    }
}

#[tokio::test]
async fn mistyped_arguments_do_not_echo_base64() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let data = b64(&noisy(png(400, 400, "x"), 3000));
    // Base64 put in image_file is that item's error, and not said back either.
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("save_to_wardrobe", json!({"items": [{"image_file": data}]})),
    )
    .await;
    let item = &structured(&resp)["results"][0];
    assert_eq!(item["status"], json!("skipped"), "{item}");
    assert!(
        item["reason"].as_str().unwrap().contains("matches no file_name"),
        "{item}"
    );
    assert!(!shares_40_chars(&resp.to_string(), &data));
    for args in [
        json!({"items": data}),
        json!({"items": [{"image_base64": data}], "image_files": data}),
    ] {
        let (_, resp) = rpc(&r, Some(&t), call("save_to_wardrobe", args)).await;
        let text = tool_error(&resp);
        assert!(text.contains("invalid type"), "{text}");
        assert!(!shares_40_chars(&resp.to_string(), &data), "{text}");
    }
    let (_, resp) = rpc(&r, Some(&t), call("find_saved", json!({"sha256s": data}))).await;
    assert!(!shares_40_chars(&tool_error(&resp), &data));
    assert!(r.w.api_log().is_empty());
}

#[tokio::test]
async fn the_wardrobe_list_marks_what_this_server_saved() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    // Added by hand, a day earlier: no record here.
    r.w.add_piece(json!({
        "id": "hand1", "created_at": 1_767_052_800, "image_url": "https://firebasestorage.example/o/h.png",
        "nobg_image_url": "https://firebasestorage.example/o/h-nobg.png", "archived": false,
        "tax": "jeans", "brand": {"name": "Levi's"}, "colours": [{"name": "Blue"}, "indigo"],
        "shop_link": "https://shop.example/jeans", "privacy": "private", "is_favorite": true,
        "size": "W32 L32", "season": ["autumn", "winter"], "worn_count": 12, "price": 90,
        "care_details": "cold wash", "comments": "favourite pair",
        "attributes": ["straight-leg", "five-pocket"], "styles": ["classic", "five-pocket"], "fabric": ["denim"],
    }));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "save_to_wardrobe",
            json!({"items": [{"image_base64": b64(&png(400, 533, "ours")), "external_id": "WRD-0042"}]}),
        ),
    )
    .await;
    let saved = structured(&resp)["results"][0].clone();
    let id = saved["id"].as_str().unwrap().to_string();
    let sha = saved["image"]["sha256"].as_str().unwrap().to_string();
    r.w.clear_log();

    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({}))).await;
    let page = structured(&resp);
    assert_eq!(
        (page["page"].clone(), page["end"].clone(), page["total"].clone()),
        (json!(0), json!(true), json!(2))
    );
    assert_eq!(
        (page["archived_total"].clone(), page["unarchived_total"].clone()),
        (json!(0), json!(2))
    );
    let pieces = page["pieces"].as_array().unwrap();
    // Newest first: ours, then the one added by hand.
    assert_eq!(pieces[0]["id"], json!(id));
    assert_eq!(pieces[0]["saved_by_us"]["external_id"], json!("WRD-0042"));
    assert_eq!(pieces[0]["saved_by_us"]["sha256"], json!(sha));
    assert!(pieces[0]["saved_by_us"]["saved_at"].is_string());
    assert_eq!(pieces[0]["shop_link"], Value::Null);
    // No background-free image yet: the cropped one.
    assert!(pieces[0]["image"].as_str().unwrap().ends_with("-cropped.png"));
    assert!(pieces[0]["created_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        pieces[1],
        json!({
            "id": "hand1", "category": "jeans", "image": "https://firebasestorage.example/o/h-nobg.png",
            "created_at": "2025-12-30T00:00:00Z", "archived": false, "brand": "Levi's",
            "shop_link": "https://shop.example/jeans", "colours": ["Blue", "indigo"],
            "tags": ["straight-leg", "five-pocket"], "styles": ["classic", "five-pocket"], "fabrics": ["denim"], "is_favorite": true,
            "privacy": "private",
        })
    );

    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "list_wardrobe",
            json!({"page": 1, "sort": "wornCount-asc", "search": "  levi's jeans "}),
        ),
    )
    .await;
    assert_eq!(structured(&resp)["pieces"], json!([]));
    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({"sort": "price-desc"}))).await;
    assert!(tool_error(&resp).contains("unknown variant"));
    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({"search": "x".repeat(101)}))).await;
    assert!(tool_error(&resp).contains("at most 100"));

    let (_, resp) = rpc(&r, Some(&t), call("get_wardrobe_piece", json!({"id": "hand1"}))).await;
    let one = structured(&resp);
    assert_eq!(one["size"], json!("W32 L32"));
    assert_eq!(one["season"], json!(["autumn", "winter"]));
    assert_eq!(
        (one["worn_count"].clone(), one["price"].clone()),
        (json!(12), json!(90))
    );
    assert_eq!(
        (one["care_details"].clone(), one["comments"].clone()),
        (json!("cold wash"), json!("favourite pair"))
    );
    assert!(one.get("saved_by_us").is_none());
    let (_, resp) = rpc(&r, Some(&t), call("get_wardrobe_piece", json!({"id": id}))).await;
    assert_eq!(structured(&resp)["saved_by_us"]["external_id"], json!("WRD-0042"));
    let (_, resp) = rpc(&r, Some(&t), call("get_wardrobe_piece", json!({"id": "../users/x"}))).await;
    assert!(!tool_error(&resp).contains("users"));
    let (_, resp) = rpc(&r, Some(&t), call("get_wardrobe_piece", json!({"id": "gone"}))).await;
    assert!(tool_error(&resp).contains("404"));

    // Exactly the web app's calls.
    let common = "onlyFavourite=false&detailed=true&generateMetadata=true";
    let queries: Vec<(String, Option<String>)> = r.w.api_log().into_iter().map(|s| (s.path, s.query)).collect();
    assert_eq!(
        queries,
        vec![
            (
                "app/v1/piece".to_string(),
                Some(format!("page=0&limit=12&userId={UID}&sort=createdAt-desc&{common}"))
            ),
            (
                "app/v1/piece".to_string(),
                Some(format!(
                    "page=1&limit=12&userId={UID}&sort=wornCount-asc&{common}&search=levi%27s+jeans"
                ))
            ),
            ("app/v1/piece/hand1".to_string(), Some(format!("userId={UID}"))),
            (format!("app/v1/piece/{id}"), Some(format!("userId={UID}"))),
            ("app/v1/piece/gone".to_string(), Some(format!("userId={UID}"))),
        ]
    );
}

#[tokio::test]
async fn find_saved_reads_the_ledger_only() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    r.w.state.lock().unwrap().folders.push("Summer".into());
    let img = png(400, 400, "both");
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "save_to_wardrobe",
            json!({"items": [{"image_base64": b64(&img), "external_id": "WRD-0005"}]}),
        ),
    )
    .await;
    let saved = structured(&resp)["results"][0].clone();
    let sha = saved["image"]["sha256"].as_str().unwrap().to_string();
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "save_to_wishlist",
            json!({"folder": "Summer", "items": [{"image_base64": b64(&img), "shop_link": r.shop.page()}]}),
        ),
    )
    .await;
    assert_eq!(structured(&resp)["results"][0]["status"], json!("saved"));
    r.w.clear_log();

    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "find_saved",
            json!({"external_ids": ["WRD-0005", "WRD-9999"], "sha256s": [sha.to_uppercase(), "0".repeat(64)]}),
        ),
    )
    .await;
    let found = structured(&resp);
    assert_eq!(
        found["external_ids"][0],
        json!({"external_id": "WRD-0005", "found": true, "saves": [{
            "destination": "wardrobe", "target": null, "id": saved["id"], "saved_at": found["external_ids"][0]["saves"][0]["saved_at"],
            "external_id": "WRD-0005", "sha256": sha,
        }]})
    );
    assert_eq!(
        found["external_ids"][1],
        json!({"external_id": "WRD-9999", "found": false, "saves": []})
    );
    // The same bytes in two places, newest first.
    let by_sha = &found["sha256s"][0];
    assert_eq!(by_sha["sha256"], json!(sha));
    let places: Vec<(Value, Value)> = by_sha["saves"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["destination"].clone(), s["target"].clone()))
        .collect();
    assert_eq!(
        places,
        vec![(json!("wishlist"), json!("Summer")), (json!("wardrobe"), Value::Null)]
    );
    assert_eq!(found["sha256s"][1]["found"], json!(false));
    assert!(r.w.log().is_empty(), "find_saved made a call");

    for (args, says) in [
        (json!({}), "give external_ids"),
        (json!({"external_ids": ["bad id"]}), "external_ids[0]"),
        (json!({"sha256s": ["abc"]}), "sha256s[0]"),
        (json!({"external_ids": vec!["WRD-1"; 101]}), "at most 100"),
    ] {
        let (_, resp) = rpc(&r, Some(&t), call("find_saved", args)).await;
        assert!(tool_error(&resp).contains(says), "{resp}");
    }
}

#[tokio::test]
async fn metadata_and_outfits_stay_on_this_server() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    // 14 pieces added by hand, oldest first, then one this server saves: two pages of 12.
    for n in 0..14 {
        r.w.add_piece(piece(
            &format!("hand{n}"),
            1_767_052_800_000 + n,
            "https://firebasestorage.example/o/h.png",
            Value::Null,
        ));
    }
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "save_to_wardrobe",
            json!({"items": [{"image_base64": b64(&png(400, 533, "tank")), "external_id": "WRD-0042"}]}),
        ),
    )
    .await;
    let ours = structured(&resp)["results"][0]["id"].as_str().unwrap().to_string();
    r.w.clear_log();

    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "set_piece_metadata",
            json!({"items": [
                {"external_id": "WRD-0042", "name": "Cactuar tank", "seasons": ["Summer"],
                 "occasions": ["Gym", "weekend"], "fit": "Relaxed", "notes": "With the black shorts"},
                {"piece_id": "hand1", "style_tags": ["Classic"], "materials": ["Denim"], "category": "Oxford Shirt",
                 "tags": ["Chest pocket"], "attributes": {"Collar": "Button-Down", "sleeve length": "long"}},
                {"piece_id": "gone"},
                {"external_id": "WRD-9999", "name": "x"},
                {"piece_id": "hand1", "name": "again"},
                {"piece_id": "../users/x"},
                {"piece_id": "hand2", "name": "y".repeat(101)},
                {"piece_id": "hand3", "external_id": "WRD-0042"},
            ]}),
        ),
    )
    .await;
    let results = structured(&resp)["results"].as_array().unwrap().clone();
    let status: Vec<&str> = results.iter().map(|x| x["status"].as_str().unwrap()).collect();
    assert_eq!(
        status,
        vec!["set", "set", "failed", "failed", "failed", "failed", "failed", "failed"]
    );
    assert_eq!(results[0]["piece_id"], json!(ours));
    assert_eq!(results[0]["external_id"], json!("WRD-0042"));
    assert_eq!(results[0]["metadata"]["seasons"], json!(["summer"]));
    assert_eq!(results[0]["metadata"]["occasions"], json!(["gym", "weekend"]));
    assert!(
        results[2]["error"].as_str().unwrap().contains("no such piece"),
        "{}",
        results[2]
    );
    assert!(
        results[3]["error"].as_str().unwrap().contains("WRD-9999"),
        "{}",
        results[3]
    );
    assert!(
        results[4]["error"].as_str().unwrap().contains("twice"),
        "{}",
        results[4]
    );
    assert!(
        !results[5]["error"].as_str().unwrap().contains("users"),
        "{}",
        results[5]
    );
    assert!(
        results[6]["error"].as_str().unwrap().contains("at most 100"),
        "{}",
        results[6]
    );
    assert!(
        results[7]["error"].as_str().unwrap().contains("not hand3"),
        "{}",
        results[7]
    );
    // Only reads: hand1 and gone were checked; ours is in the ledger. Nothing was sent to Whering.
    assert!(r.w.writes().is_empty());
    let checked: Vec<String> = r.w.api_log().into_iter().map(|s| s.path).collect();
    assert_eq!(checked, vec!["app/v1/piece/hand1", "app/v1/piece/gone"]);

    // Merge keeps what is left out; an empty string clears.
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("set_piece_metadata", json!({"items": [{"piece_id": ours, "fit": ""}]})),
    )
    .await;
    let m = &structured(&resp)["results"][0];
    assert_eq!(
        (m["status"].clone(), m["metadata"]["name"].clone()),
        (json!("set"), json!("Cactuar tank"))
    );
    assert!(m["metadata"].get("fit").is_none());
    // Replace clears what is left out.
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "set_piece_metadata",
            json!({"replace": true, "items": [{"piece_id": "hand1", "notes": "Dark wash", "category": "Oxford Shirt", "attributes": {"collar": "button-down"}}]}),
        ),
    )
    .await;
    let m = &structured(&resp)["results"][0]["metadata"];
    assert_eq!(m["notes"], json!("Dark wash"));
    assert!(m.get("style_tags").is_none(), "{m}");

    // A tag Whering gave hand4 itself.
    r.w.state
        .lock()
        .unwrap()
        .pieces
        .iter_mut()
        .find(|p| p["id"] == json!("hand4"))
        .unwrap()["attributes"] = json!(["round-neck", "short-sleeve"]);
    // The plain list shows metadata; filtered lists read the whole wardrobe once and page it themselves.
    r.w.clear_log();
    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({}))).await;
    let page = structured(&resp);
    assert_eq!(page["pieces"][0]["id"], json!(ours));
    assert_eq!(page["pieces"][0]["metadata"]["name"], json!("Cactuar tank"));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("list_wardrobe", json!({"seasons": ["SUMMER", "winter"]})),
    )
    .await;
    let page = structured(&resp);
    assert_eq!(
        (page["matched"].clone(), page["total"].clone(), page["end"].clone()),
        (json!(1), json!(15), json!(true))
    );
    assert_eq!(page["pieces"][0]["id"], json!(ours));
    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({"has_metadata": false}))).await;
    let page = structured(&resp);
    assert_eq!(
        (page["matched"].clone(), page["end"].clone()),
        (json!(13), json!(false))
    );
    assert_eq!(page["pieces"].as_array().unwrap().len(), 12);
    assert!(page["pieces"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p.get("metadata").is_none()));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("list_wardrobe", json!({"has_metadata": false, "page": 1})),
    )
    .await;
    let page = structured(&resp);
    assert_eq!(
        (page["pieces"].as_array().unwrap().len(), page["end"].clone()),
        (1, json!(true))
    );
    assert_eq!(page["pieces"][0]["id"], json!("hand0"));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("list_wardrobe", json!({"metadata_text": "dark WASH"})),
    )
    .await;
    assert_eq!(structured(&resp)["pieces"][0]["id"], json!("hand1"));
    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({"occasions": ["work"]}))).await;
    assert_eq!(structured(&resp)["matched"], json!(0));
    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({"tags": ["Round neck"]}))).await;
    let page = structured(&resp);
    assert_eq!(
        (page["matched"].clone(), page["pieces"][0]["id"].clone()),
        (json!(1), json!("hand4"))
    );
    assert_eq!(page["pieces"][0]["tags"], json!(["round-neck", "short-sleeve"]));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("list_wardrobe", json!({"attributes": {"collar": "button down"}})),
    )
    .await;
    assert_eq!(structured(&resp)["pieces"][0]["id"], json!("hand1"));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "list_wardrobe",
            json!({"attributes": {"collar": "*"}, "category": "oxford"}),
        ),
    )
    .await;
    assert_eq!(structured(&resp)["matched"], json!(1));
    // What is left to describe: no collar recorded yet, 14 of the 15.
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("list_wardrobe", json!({"missing_attributes": ["Collar"]})),
    )
    .await;
    assert_eq!(structured(&resp)["matched"], json!(14));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("list_wardrobe", json!({"attributes": {"bad key!": "x"}})),
    )
    .await;
    assert!(tool_error(&resp).contains("attribute key"));
    // One plain page, then two pages for the first filtered list; the rest came from that read.
    let lists = r.w.api_log().iter().filter(|s| s.path == "app/v1/piece").count();
    assert_eq!(lists, 3);

    let (_, resp) = rpc(&r, Some(&t), call("get_wardrobe_taxonomy", json!({}))).await;
    let tax = structured(&resp);
    assert_eq!(
        tax["whering"],
        json!({"colours": [], "brands": [], "tags": ["round-neck", "short-sleeve"]})
    );
    assert_eq!(tax["metadata"]["pieces"], json!(2));
    assert_eq!(
        tax["metadata"]["attributes"]["collar"],
        json!([{"value": "button-down", "pieces": 1}])
    );
    assert_eq!(
        tax["metadata"]["categories"],
        json!([{"value": "oxford shirt", "pieces": 1}])
    );
    assert!(tax["suggested_attributes"]
        .as_array()
        .unwrap()
        .contains(&json!("neckline")));
    assert_eq!(
        tax["metadata"]["occasions"],
        json!([{"value": "gym", "pieces": 1}, {"value": "weekend", "pieces": 1}])
    );
    assert_eq!(tax["outfits"], json!(0));

    // Outfits: the same pieces make the same outfit.
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "create_outfit",
            json!({"piece_ids": [ours, "hand1"], "name": "Weekend run", "occasions": ["Weekend"]}),
        ),
    )
    .await;
    let made = structured(&resp).clone();
    assert_eq!(made["status"], json!("created"));
    let oid = made["outfit"]["id"].as_str().unwrap().to_string();
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("create_outfit", json!({"piece_ids": ["hand1", ours]})),
    )
    .await;
    assert_eq!(structured(&resp)["status"], json!("exists"));
    assert_eq!(structured(&resp)["outfit"]["name"], json!("Weekend run"));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("create_outfit", json!({"piece_ids": ["hand1", "gone"]})),
    )
    .await;
    assert!(tool_error(&resp).contains("not in the wardrobe: gone"));
    let (_, resp) = rpc(&r, Some(&t), call("create_outfit", json!({"piece_ids": []}))).await;
    assert!(tool_error(&resp).contains("1 to 20"));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("list_outfits", json!({"piece_id": "hand1", "occasion": "weekend"})),
    )
    .await;
    assert_eq!(structured(&resp)["total"], json!(1));
    let (_, resp) = rpc(&r, Some(&t), call("list_outfits", json!({"piece_id": "hand2"}))).await;
    assert_eq!(structured(&resp)["total"], json!(0));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call("get_wardrobe_piece", json!({"external_id": "WRD-0042"})),
    )
    .await;
    let one = structured(&resp);
    assert_eq!(one["metadata"]["name"], json!("Cactuar tank"));
    assert_eq!(one["outfits"], json!([{"id": oid, "name": "Weekend run"}]));
    let (_, resp) = rpc(&r, Some(&t), call("delete_outfit", json!({"id": oid}))).await;
    assert_eq!(structured(&resp)["deleted"], json!(true));
    let (_, resp) = rpc(&r, Some(&t), call("list_outfits", json!({}))).await;
    assert_eq!(structured(&resp)["total"], json!(0));

    // Kept in overlay.json beside the ledger; never sent to Whering.
    assert!(r.w.writes().is_empty());
    let kept = std::fs::read_to_string(r.dir.path().join("overlay.json")).unwrap();
    assert!(kept.contains("Cactuar tank") && kept.contains("Dark wash"));
    assert!(!ledger_text(&r).contains("Cactuar"));
}

#[tokio::test]
async fn whering_tags_change_one_piece_at_a_time() {
    let r = start().await;
    let t = r.iss.token(OWNER, CLIENT);
    initialize(&r, &t).await;
    let mut shirt = piece(
        "shirt1",
        1_767_052_800_000,
        "https://firebasestorage.example/o/s.png",
        Value::Null,
    );
    shirt["attributes"] = json!(["short-sleeve", "minimal", "street"]);
    shirt["styles"] = json!(["minimal", "street"]);
    r.w.add_piece(shirt);
    let mut tee = piece(
        "tee1",
        1_767_052_900_000,
        "https://firebasestorage.example/o/t.png",
        Value::Null,
    );
    tee["attributes"] = json!(["Round-Neck"]);
    r.w.add_piece(tee);
    r.w.clear_log();

    // A dry run reads and reports, and sends nothing.
    let edit =
        json!({"piece_id": "shirt1", "add_tags": ["Collar", "point collar", "collar"], "remove_tags": ["STREET"]});
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "update_wardrobe_items",
            json!({"dry_run": true, "items": [edit.clone()]}),
        ),
    )
    .await;
    let out = structured(&resp);
    assert_eq!(out["dry_run"], json!(true));
    let want = json!({
        "piece_id": "shirt1", "status": "would_update",
        "tags_before": ["short-sleeve", "minimal", "street"],
        "tags": ["short-sleeve", "minimal", "collar", "point-collar"],
        "added": ["collar", "point-collar"], "removed": ["street"],
        "still_in_styles": ["street"], "new_to_this_wardrobe": ["collar", "point-collar"],
    });
    assert_eq!(out["results"][0], want);
    assert!(r.w.writes().is_empty());
    r.w.clear_log();

    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "update_wardrobe_items",
            json!({"items": [
                edit,
                {"piece_id": "tee1", "add_tags": ["round neck"]},
                {"piece_id": "gone", "add_tags": ["collar"]},
                {"piece_id": "shirt1", "add_tags": ["plain"]},
                {"piece_id": "p2", "add_tags": ["bad tag!"]},
                {"piece_id": "p3"},
                {"piece_id": "p4", "add_tags": ["collar"], "remove_tags": ["Collar"]},
                {"piece_id": "../users/x", "add_tags": ["collar"]},
            ]}),
        ),
    )
    .await;
    let results = structured(&resp)["results"].as_array().unwrap().clone();
    let mut updated = want.clone();
    updated["status"] = json!("updated");
    updated["new_to_this_wardrobe"] = json!(["collar", "point-collar"]);
    assert_eq!(results[0], updated);
    assert_eq!(
        results[1],
        json!({"piece_id": "tee1", "status": "unchanged", "tags_before": ["Round-Neck"], "tags": ["Round-Neck"]})
    );
    let error = |i: usize| results[i]["error"].as_str().unwrap().to_string();
    assert_eq!(results[2]["status"], json!("failed"));
    assert!(error(2).contains("no such piece"), "{}", error(2));
    assert!(error(3).contains("in this call twice"), "{}", error(3));
    assert!(error(4).starts_with("add_tags[0]: a tag is"), "{}", error(4));
    assert!(error(5).contains("give add_tags, remove_tags or both"), "{}", error(5));
    assert!(error(6).contains("in both add_tags and remove_tags"), "{}", error(6));
    assert!(error(7).contains("not a piece id"), "{}", error(7));
    assert!(results[2..].iter().all(|x| x["status"] == json!("failed")));

    // One edit went out, as Whering takes it: the whole tag list, styles untouched.
    let writes = r.w.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        (
            writes[0].method.as_str(),
            writes[0].path.as_str(),
            writes[0].query.as_deref()
        ),
        ("PATCH", "app/v1/piece/shirt1", Some(format!("userId={UID}").as_str()))
    );
    assert_eq!(
        writes[0].body,
        r#"{"attributes":["short-sleeve","minimal","collar","point-collar"]}"#
    );
    assert_eq!(writes[0].content_type.as_deref(), Some("application/json"));
    let reads: Vec<String> =
        r.w.api_log()
            .iter()
            .filter(|s| s.method == "GET" && s.path.starts_with("app/v1/piece/"))
            .map(|s| s.path.clone())
            .collect();
    assert_eq!(
        reads,
        vec!["app/v1/piece/shirt1", "app/v1/piece/tee1", "app/v1/piece/gone"]
    );

    // The piece reads back changed, and the wardrobe filters by its new tags at once.
    let (_, resp) = rpc(&r, Some(&t), call("get_wardrobe_piece", json!({"id": "shirt1"}))).await;
    let one = structured(&resp);
    assert_eq!(
        one["tags"],
        json!(["short-sleeve", "minimal", "collar", "point-collar"])
    );
    assert_eq!(one["styles"], json!(["minimal", "street"]));
    let (_, resp) = rpc(&r, Some(&t), call("list_wardrobe", json!({"tags": ["Point Collar"]}))).await;
    assert_eq!(structured(&resp)["matched"], json!(1));

    // Sent again: nothing left to change. Now a known tag, it is no longer new.
    let again = json!({"piece_id": "shirt1", "add_tags": ["collar"], "remove_tags": ["street"]});
    let (_, resp) = rpc(&r, Some(&t), call("update_wardrobe_items", json!({"items": [again]}))).await;
    assert_eq!(structured(&resp)["results"][0]["status"], json!("unchanged"));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "update_wardrobe_items",
            json!({"dry_run": true, "items": [{"piece_id": "tee1", "add_tags": ["collar", "plain"]}]}),
        ),
    )
    .await;
    assert_eq!(
        structured(&resp)["results"][0]["new_to_this_wardrobe"],
        json!(["plain"])
    );

    // A refusal is that piece's failure.
    r.w.state.lock().unwrap().fail_next = Some((500, "boom".into()));
    let (_, resp) = rpc(
        &r,
        Some(&t),
        call(
            "update_wardrobe_items",
            json!({"items": [{"piece_id": "tee1", "remove_tags": ["round-neck"]}]}),
        ),
    )
    .await;
    let res = &structured(&resp)["results"][0];
    assert_eq!(res["status"], json!("failed"));
    assert!(
        res["error"].as_str().unwrap().contains("Whering refused the change"),
        "{res}"
    );
    assert!(res["error"].as_str().unwrap().contains("boom"), "{res}");

    // At most 25 pieces a call.
    let many: Vec<Value> = (0..26)
        .map(|i| json!({"piece_id": format!("p{i}"), "add_tags": ["collar"]}))
        .collect();
    let (_, resp) = rpc(&r, Some(&t), call("update_wardrobe_items", json!({"items": many}))).await;
    assert!(tool_error(&resp).contains("1 to 25"));
    let m = reqwest::get(format!("{}/metrics", r.url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        m.contains(r#"wardrobe_items_total{destination="tags",status="updated"} 1"#),
        "{m}"
    );
}
