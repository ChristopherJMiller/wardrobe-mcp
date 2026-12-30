//! The server over HTTP, as an MCP client sees it.

mod common;

use std::io::Write;
use std::sync::Arc;

use common::*;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wardrobe_mcp::auth::{AllowList, Verifier};
use wardrobe_mcp::images::ImageFetcher;
use wardrobe_mcp::ledger::Ledger;
use wardrobe_mcp::metrics::Metrics;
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
    _dir: tempfile::TempDir,
}

async fn start() -> Running {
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
    });
    let router = wardrobe_mcp::http::router(app, verifier, &[], CancellationToken::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Running {
        url: format!("http://{addr}"),
        iss,
        w,
        shop,
        _emails: emails,
        _dir: dir,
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
            "create_wishlist_folder",
            "find_product_images",
            "list_moodboards",
            "list_wishlist_folders",
            "save_to_wardrobe",
            "save_to_wishlist",
            "whering_status",
        ]
    );
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let read_only = [
            "whering_status",
            "find_product_images",
            "list_moodboards",
            "list_wishlist_folders",
        ]
        .contains(&name);
        assert_eq!(tool["annotations"]["readOnlyHint"], json!(read_only), "{tool}");
        assert_eq!(tool["annotations"]["openWorldHint"], json!(true), "{tool}");
        if !read_only {
            assert_eq!(tool["annotations"]["destructiveHint"], json!(false), "{tool}");
        }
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
