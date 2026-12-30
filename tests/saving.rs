//! Batches: the extension's single-item flow repeated, at a pace, within caps, without repeats.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wardrobe_mcp::images::{ImageFetcher, MAX_IMAGE_BYTES};
use wardrobe_mcp::ledger::{Action, Ledger};
use wardrobe_mcp::metrics::Metrics;
use wardrobe_mcp::saver::{BatchOut, ChatFile, FileRef, ItemIn, Limits, Saver, Status, Target};

struct Rig {
    w: FakeWhering,
    shop: FakeShop,
    dir: tempfile::TempDir,
}

fn quick() -> Limits {
    Limits {
        min_gap: Duration::from_millis(20),
        per_hour: 60,
        per_day: 150,
        per_call: 10,
        call_budget: Duration::from_secs(30),
    }
}

impl Rig {
    async fn new() -> Rig {
        Rig {
            w: FakeWhering::start().await,
            shop: FakeShop::start().await,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn saver(&self, limits: Limits) -> Saver {
        let metrics = Arc::new(Metrics::default());
        Saver::new(
            self.w.whering_with(metrics.clone()),
            ImageFetcher::for_tests(),
            Ledger::open(self.dir.path()).unwrap(),
            limits,
            metrics,
        )
    }

    fn item(&self, w: u32, h: u32, tag: &str) -> ItemIn {
        ItemIn::url(self.shop.img(w, h, tag), Some(self.shop.page()))
    }

    fn ledger_text(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("ledger.jsonl")).unwrap()
    }

    /// Serve files and return them as the saver gets them from a tool call.
    fn files(&self, files: Vec<(&str, &str, Vec<u8>)>) -> Vec<ChatFile> {
        files
            .into_iter()
            .map(|(name, ct, bytes)| serde_json::from_value(self.shop.file(name, ct, bytes)).unwrap())
            .collect()
    }
}

fn statuses(out: &BatchOut) -> Vec<Status> {
    out.results.iter().map(|r| r.status).collect()
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The JSON body of a piece write, checked to be `{"image_url": <stored image>}` and nothing else.
fn bare_piece_body(body: &str) {
    let v: Value = serde_json::from_str(body).unwrap();
    let url = v["image_url"].as_str().unwrap();
    assert_eq!(body, format!(r#"{{"image_url":"{url}"}}"#));
}

#[tokio::test]
async fn saves_to_the_wardrobe_one_item_at_a_time() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let out = s
        .save(
            Target::Wardrobe,
            vec![r.item(400, 533, "a"), r.item(800, 600, "b")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved, Status::Saved]);
    assert!(out
        .results
        .iter()
        .all(|i| i.id.as_deref().is_some_and(|id| id.starts_with('p'))));
    assert!(out.note.as_deref().unwrap().contains("public"));
    let writes = r.w.writes();
    let order: Vec<&str> = writes.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(
        order,
        vec![
            "app/v1/bucket/image",
            "app/v1/piece",
            "app/v1/bucket/image",
            "app/v1/piece"
        ]
    );
    assert_eq!(writes[0].parts[0].text.as_deref(), Some("piece"));
    assert_eq!(writes[0].parts[1].content_type.as_deref(), Some("image/png"));
    let piece: serde_json::Value = serde_json::from_str(&writes[1].body).unwrap();
    assert_eq!(piece["shop_link"], r.shop.page());
    assert!(piece["image_url"]
        .as_str()
        .unwrap()
        .starts_with("https://firebasestorage.example/"));
    // The image was fetched with the extension's Accept header, and an honest user agent.
    let hits = r.shop.hits.lock().unwrap().clone();
    assert_eq!(
        hits[0].1.as_deref(),
        Some("image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
    );
    assert_eq!(hits[0].2.as_deref(), Some("wardrobe-mcp-tests"));
}

#[tokio::test]
async fn a_resent_batch_makes_no_duplicates() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let batch = vec![r.item(400, 533, "a"), r.item(800, 600, "b")];
    s.save(Target::Wardrobe, batch.clone(), false, false).await.unwrap();
    r.w.clear_log();

    // Same URLs: skipped before fetching anything.
    let again = s.save(Target::Wardrobe, batch.clone(), false, false).await.unwrap();
    assert_eq!(statuses(&again), vec![Status::Duplicate, Status::Duplicate]);
    assert!(again.results[0].saved_before.as_ref().unwrap()["id"].is_string());
    assert!(r.w.writes().is_empty());

    // The same bytes at another URL: skipped after fetching.
    let mut moved = r.item(400, 533, "a");
    moved.image_url = Some(format!("{}?cachebust=1", moved.image_url.unwrap()));
    let out = s
        .save(Target::Wardrobe, vec![moved.clone()], false, false)
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Duplicate]);
    assert!(r.w.writes().is_empty());

    // Unless forced. And a restart keeps the memory.
    let s2 = r.saver(quick());
    let out = s2
        .save(Target::Wardrobe, vec![batch[0].clone()], false, false)
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Duplicate]);
    let out = s2
        .save(Target::Wardrobe, vec![batch[0].clone()], false, true)
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);

    // The same image to a wishlist is not a repeat of the wardrobe save.
    r.w.state.lock().unwrap().folders.push("Summer".into());
    let out = s2
        .save(
            Target::Wishlist {
                folder: "Summer".into(),
            },
            vec![batch[0].clone()],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);
}

#[tokio::test]
async fn dry_run_sends_nothing() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let out = s
        .save(Target::Wardrobe, vec![r.item(400, 533, "a")], true, false)
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::WouldSave]);
    let img = out.results[0].image.as_ref().unwrap();
    assert_eq!(
        (img.width, img.height, img.content_type.as_str()),
        (400, 533, "image/png")
    );
    assert!(r.w.api_log().is_empty());
    assert_eq!(s.usage(), (0, 0));
    // And it is not remembered as saved.
    let out = s
        .save(Target::Wardrobe, vec![r.item(400, 533, "a")], false, false)
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);
}

#[tokio::test]
async fn images_the_extension_would_not_offer_are_skipped() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let base = &r.shop.url;
    let items = vec![
        r.item(150, 400, "small"),
        ItemIn::url(format!("{base}/img/logo.svg"), Some(r.shop.page())),
        ItemIn::url(format!("{base}/img/page.html"), Some(r.shop.page())),
        ItemIn::url(format!("{base}/img/missing"), Some(r.shop.page())),
        ItemIn::url(r.shop.img(400, 400, "badshop"), Some("not a link".into())),
        ItemIn::url("http://10.0.0.1/a.png", Some(r.shop.page())),
        r.item(400, 533, "fine"),
    ];
    let out = s.save(Target::Wardrobe, items, false, false).await.unwrap();
    assert_eq!(
        statuses(&out),
        vec![
            Status::Skipped,
            Status::Skipped,
            Status::Skipped,
            Status::Skipped,
            Status::Skipped,
            Status::Skipped,
            Status::Saved
        ]
    );
    let reasons: Vec<&str> = out.results.iter().filter_map(|i| i.reason.as_deref()).collect();
    assert!(reasons[0].contains("150x400"), "{reasons:?}");
    assert!(reasons[1].contains("SVG"));
    assert!(reasons[2].contains("text/html"));
    assert!(reasons[3].contains("404"));
    assert!(reasons[4].contains("shop_link"));
    assert!(reasons[5].contains("private"));
    assert_eq!(r.w.writes().len(), 2);
}

#[tokio::test]
async fn too_many_items_in_one_call() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let items: Vec<ItemIn> = (0..11).map(|i| r.item(400, 400, &i.to_string())).collect();
    assert!(s
        .save(Target::Wardrobe, items, false, false)
        .await
        .unwrap_err()
        .contains("at most 10"));
    assert!(s.save(Target::Wardrobe, vec![], false, false).await.is_err());
}

#[tokio::test]
async fn caps_stop_a_batch_and_say_when() {
    let r = Rig::new().await;
    let s = r.saver(Limits { per_hour: 2, ..quick() });
    let items: Vec<ItemIn> = (0..4).map(|i| r.item(400, 400, &i.to_string())).collect();
    let out = s.save(Target::Wardrobe, items, false, false).await.unwrap();
    assert_eq!(
        statuses(&out),
        vec![Status::Saved, Status::Saved, Status::NotAttempted, Status::NotAttempted]
    );
    assert!(out.results[2].reason.as_deref().unwrap().contains("hourly cap of 2"));
    assert!(out.results[2].reason.as_deref().unwrap().contains("allowed after"));
    assert!(out.note.as_deref().unwrap().contains("Send the same batch again"));
    assert_eq!(s.usage(), (2, 2));
    // Creations count too.
    assert!(s
        .create(Action::CreateMoodboard, "Fits")
        .await
        .unwrap_err()
        .contains("hourly cap"));
}

#[tokio::test]
async fn items_keep_a_pace_and_a_time_budget() {
    let r = Rig::new().await;
    let s = r.saver(Limits {
        min_gap: Duration::from_millis(400),
        ..quick()
    });
    let started = std::time::Instant::now();
    let out = s
        .save(
            Target::Wardrobe,
            (0..3).map(|i| r.item(400, 400, &i.to_string())).collect(),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved; 3]);
    assert!(
        started.elapsed() >= Duration::from_millis(800),
        "{:?}",
        started.elapsed()
    );

    // A gap longer than what is left of the budget: the rest waits for the next call.
    let s = r.saver(Limits {
        min_gap: Duration::from_secs(16),
        call_budget: Duration::from_secs(16),
        ..quick()
    });
    let out = s
        .save(
            Target::Wardrobe,
            (5..8).map(|i| r.item(400, 400, &i.to_string())).collect(),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        statuses(&out),
        vec![Status::Saved, Status::NotAttempted, Status::NotAttempted]
    );
    assert!(out.results[1].reason.as_deref().unwrap().contains("time budget"));
}

#[tokio::test]
async fn one_failure_does_not_stop_the_rest_but_a_broken_link_does() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    r.w.state.lock().unwrap().fail_next = Some((500, "Internal error".into()));
    let out = s
        .save(
            Target::Wardrobe,
            vec![r.item(400, 400, "a"), r.item(400, 400, "b")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Failed, Status::Saved]);
    assert!(out.results[0].reason.as_deref().unwrap().contains("Internal error"));
    // A failed save is not a duplicate: it can be retried.
    let out = s
        .save(Target::Wardrobe, vec![r.item(400, 400, "a")], false, false)
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);

    r.w.state.lock().unwrap().revoked = true;
    s.whering.session().invalidate().await;
    let out = s
        .save(
            Target::Wardrobe,
            vec![r.item(400, 400, "c"), r.item(400, 400, "d")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Failed, Status::NotAttempted]);
    assert!(out.results[1].reason.as_deref().unwrap().contains("link is broken"));
}

#[tokio::test]
async fn wishlists_and_moodboards() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    s.create(Action::CreateFolder, "Summer").await.unwrap();
    let board = s.create(Action::CreateMoodboard, "Fits").await.unwrap();
    let id = board["id"].as_str().unwrap().to_string();
    r.w.clear_log();

    let out = s
        .save(
            Target::Wishlist {
                folder: "Summer".into(),
            },
            vec![r.item(400, 400, "w")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);
    let out = s
        .save(
            Target::Moodboard { id: id.clone() },
            vec![ItemIn::url(r.shop.img(500, 500, "m"), None)],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);
    let writes = r.w.writes();
    assert_eq!(writes[0].parts[0].text.as_deref(), Some("wishlist"));
    assert_eq!(writes[1].path, "app/v1/wishlists/items");
    let item: serde_json::Value = serde_json::from_str(&writes[1].body).unwrap();
    assert_eq!(item["folders"], serde_json::json!(["Summer"]));
    assert_eq!(item["url"], r.shop.page());
    assert_eq!(writes[2].parts[0].text.as_deref(), Some("moodboard"));
    assert_eq!(writes[3].method, "PATCH");
    assert_eq!(writes[3].path, format!("app/v1/moodboards/{id}"));
    assert_eq!(s.usage(), (4, 4));
    assert!(s.create(Action::CreateFolder, "  ").await.is_err());
}

#[tokio::test]
async fn saves_base64_images() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let a = noisy(png(400, 533, "a"), 3000);
    let b = noisy(png(640, 480, "b"), 3000);
    let c = noisy(jpeg(800, 600, "c"), 3000);
    let wrapped: String = b64(&b)
        .trim_end_matches('=')
        .as_bytes()
        .chunks(76)
        .map(|l| std::str::from_utf8(l).unwrap())
        .collect::<Vec<_>>()
        .join("\r\n");
    let items = vec![
        ItemIn::base64(b64(&a), None),
        // The data URI says GIF, and has line breaks and no padding: the bytes are a PNG.
        ItemIn::base64(format!("data:image/gif;base64,{wrapped}"), Some(r.shop.page())),
        ItemIn::base64(format!("data:image/jpeg;base64,{}", b64(&c)), None).external_id("WRD-0001"),
    ];
    let out = s.save(Target::Wardrobe, items, false, false).await.unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved; 3]);
    for (res, bytes, t) in [
        (&out.results[0], &a, "image/png"),
        (&out.results[1], &b, "image/png"),
        (&out.results[2], &c, "image/jpeg"),
    ] {
        assert_eq!(res.source, Some("base64"));
        assert!(res.image_url.is_none());
        assert!(res.id.as_deref().is_some_and(|id| id.starts_with('p')), "{res:?}");
        let img = res.image.as_ref().unwrap();
        assert_eq!((img.content_type.as_str(), img.bytes), (t, bytes.len()));
        assert_eq!(img.sha256, sha(bytes));
    }
    assert_eq!(out.results[2].external_id.as_deref(), Some("WRD-0001"));
    let img = out.results[0].image.as_ref().unwrap();
    assert_eq!((img.width, img.height), (400, 533));

    // The bytes are uploaded as decoded, typed by what they are.
    let writes = r.w.writes();
    for (i, bytes, t) in [(0, &a, "image/png"), (2, &b, "image/png"), (4, &c, "image/jpeg")] {
        assert_eq!(writes[i].parts[1].content_type.as_deref(), Some(t));
        assert_eq!(writes[i].parts[1].len, bytes.len());
    }
    bare_piece_body(&writes[1].body);
    let with_shop: Value = serde_json::from_str(&writes[3].body).unwrap();
    assert_eq!(with_shop["shop_link"], json!(r.shop.page()));
    bare_piece_body(&writes[5].body);

    // Nothing of the data is said back or kept.
    let said = serde_json::to_string(&out).unwrap();
    let kept = r.ledger_text();
    for bytes in [&a, &b, &c] {
        assert!(!shares_40_chars(&said, &b64(bytes)));
        assert!(!shares_40_chars(&kept, &b64(bytes)));
    }
    assert_eq!(kept.matches(r#""source":"base64""#).count(), 3);

    // Sent again: duplicates by their bytes (and the id).
    let again = s
        .save(
            Target::Wardrobe,
            vec![
                ItemIn::base64(b64(&a), None),
                ItemIn::base64(b64(&c), None).external_id("WRD-0001"),
            ],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&again), vec![Status::Duplicate, Status::Duplicate]);
    assert_eq!(again.results[0].saved_before.as_ref().unwrap()["matched"], "sha256");
    assert_eq!(
        again.results[1].saved_before.as_ref().unwrap()["matched"],
        "external_id"
    );
}

#[tokio::test]
async fn base64_images_that_are_refused() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let mut huge = png(800, 800, "huge");
    huge.resize(MAX_IMAGE_BYTES + 1024, 7);
    let payloads = [
        "this is not base64, is it?".repeat(4),
        b64(&noisy(gif(400, 400), 2000)),
        b64(&noisy(png(150, 600, "small"), 2000)),
        b64(&huge),
        "data:image/png;base64,".to_string(),
        format!("data:image/png,{}", b64(&noisy(png(400, 400, "plain"), 100))),
    ];
    let mut items: Vec<ItemIn> = payloads.iter().map(|p| ItemIn::base64(p.clone(), None)).collect();
    items.push(ItemIn::base64(b64(&png(400, 400, "fine")), None));
    let out = s.save(Target::Wardrobe, items, false, false).await.unwrap();
    let mut want = vec![Status::Skipped; 6];
    want.push(Status::Saved);
    assert_eq!(statuses(&out), want);
    let reasons: Vec<&str> = out.results.iter().filter_map(|i| i.reason.as_deref()).collect();
    assert!(reasons[0].contains("not valid base64"), "{reasons:?}");
    assert!(reasons[1].contains("GIF") && reasons[1].contains("JPEG, PNG or WebP"));
    assert!(reasons[2].contains("150x600"));
    assert!(reasons[3].contains("larger than 15 MB"));
    assert!(reasons[4].contains("no data"));
    assert!(reasons[5].contains(";base64"));
    assert!(out.results.iter().all(|i| i.source == Some("base64")));
    assert_eq!(r.w.writes().len(), 2);
    let said = serde_json::to_string(&out).unwrap();
    for p in &payloads {
        assert!(!shares_40_chars(&said, p));
    }
    assert!(said.len() < 10_000, "{} bytes", said.len());
}

#[tokio::test]
async fn attached_files() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let photo = noisy(jpeg(1200, 1600, "f0"), 2000);
    let shot = noisy(png(900, 900, "f1"), 2000);
    let mut files = r.files(vec![
        ("IMG_0001.jpg", "image/jpeg", photo.clone()),
        // ChatGPT's type disagrees with the bytes: the bytes win.
        ("IMG_0002.heic", "image/heic", shot.clone()),
        ("anim.gif", "image/gif", gif(400, 400)),
    ]);
    files.push(ChatFile {
        download_url: "http://10.0.0.1/files/x?sig=1".into(),
        file_id: "file_private".into(),
        mime_type: None,
        file_name: None,
    });
    let items = vec![
        ItemIn::file(0, None).external_id("WRD-0007"),
        ItemIn::file(1, Some(r.shop.page())),
        ItemIn::file(2, None),
        ItemIn::file(3, None),
        ItemIn::file(4, None),
    ];
    let out = s
        .save_with_files(Target::Wardrobe, items, &files, false, false)
        .await
        .unwrap();
    assert_eq!(
        statuses(&out),
        vec![
            Status::Saved,
            Status::Saved,
            Status::Skipped,
            Status::Skipped,
            Status::Skipped
        ]
    );
    let first = &out.results[0];
    assert_eq!(first.source, Some("file"));
    let f = first.file.as_ref().unwrap();
    assert_eq!(
        (f.index, f.file_id.as_deref(), f.file_name.as_deref()),
        (0, Some("file_IMG_0001.jpg"), Some("IMG_0001.jpg"))
    );
    assert!(first.id.is_some());
    assert_eq!(first.image.as_ref().unwrap().content_type, "image/jpeg");
    assert_eq!(first.image.as_ref().unwrap().sha256, sha(&photo));
    assert_eq!(out.results[1].image.as_ref().unwrap().content_type, "image/png");
    assert!(out.results[2].reason.as_deref().unwrap().contains("GIF"));
    assert!(out.results[3].reason.as_deref().unwrap().contains("private"));
    let range = out.results[4].reason.as_deref().unwrap();
    assert!(range.contains("out of range") && range.contains("4 files"), "{range}");

    let writes = r.w.writes();
    assert_eq!(writes[0].parts[1].content_type.as_deref(), Some("image/jpeg"));
    assert_eq!(writes[0].parts[1].len, photo.len());
    assert_eq!(writes[2].parts[1].content_type.as_deref(), Some("image/png"));
    bare_piece_body(&writes[1].body);
    // Downloaded like an image URL: the extension's Accept header, the honest user agent.
    let hits = r.shop.hits.lock().unwrap().clone();
    let hit = hits.iter().find(|h| h.0 == "/files/IMG_0001.jpg").unwrap();
    assert_eq!(hit.2.as_deref(), Some("wardrobe-mcp-tests"));

    // The signed URLs are in neither the results nor the ledger.
    let said = serde_json::to_string(&out).unwrap();
    let kept = r.ledger_text();
    for text in [&said, &kept] {
        assert!(
            !text.contains("/files/") && !text.contains(FILE_SIG) && !text.contains("sig="),
            "{text}"
        );
    }
    assert!(kept.contains(r#""file_name":"IMG_0001.jpg""#), "{kept}");
    assert!(kept.contains(r#""external_id":"WRD-0007""#));

    // Sent again, the same files are duplicates by their bytes.
    let again = s
        .save_with_files(
            Target::Wardrobe,
            vec![ItemIn::file(0, None), ItemIn::file(1, Some(r.shop.page()))],
            &files,
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&again), vec![Status::Duplicate, Status::Duplicate]);
}

#[tokio::test]
async fn each_item_names_one_image() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let files = r.files(vec![("a.png", "image/png", png(400, 400, "file"))]);
    let data = b64(&noisy(png(400, 400, "both"), 600));
    let items = vec![
        ItemIn {
            shop_link: Some(r.shop.page()),
            ..ItemIn::default()
        },
        ItemIn {
            image_base64: Some(data.clone()),
            ..r.item(400, 400, "both")
        },
        ItemIn {
            image_file: Some(FileRef::Index(0)),
            ..r.item(400, 400, "both")
        },
        ItemIn::url(format!("data:image/png;base64,{data}"), None),
        ItemIn {
            image_url: Some("   ".into()),
            image_base64: Some(" ".into()),
            image_file: Some(FileRef::Index(0)),
            ..ItemIn::default()
        },
        r.item(400, 400, "fine"),
    ];
    let out = s
        .save_with_files(Target::Wardrobe, items, &files, false, false)
        .await
        .unwrap();
    assert_eq!(
        statuses(&out),
        vec![
            Status::Skipped,
            Status::Skipped,
            Status::Skipped,
            Status::Skipped,
            Status::Saved,
            Status::Saved
        ]
    );
    let reasons: Vec<&str> = out.results.iter().filter_map(|i| i.reason.as_deref()).collect();
    assert!(
        reasons[0].contains("one of image_url, image_base64 or image_file"),
        "{reasons:?}"
    );
    assert!(reasons[1].contains("only one") && reasons[1].contains("image_url and image_base64"));
    assert!(reasons[2].contains("image_url and image_file"));
    assert!(reasons[3].contains("send it as image_base64"));
    assert_eq!((out.results[0].source, out.results[1].source), (None, None));
    // A data URI given as a URL is not said back.
    assert_eq!(out.results[3].image_url, None);
    // Blank fields do not count: the fifth item is its file.
    assert_eq!(out.results[4].source, Some("file"));
    assert!(!shares_40_chars(&serde_json::to_string(&out).unwrap(), &data));
}

#[tokio::test]
async fn external_ids_are_duplicate_keys() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let out = s
        .save(
            Target::Wardrobe,
            vec![r.item(400, 400, "a").external_id("WRD-0005")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);
    assert_eq!(out.results[0].external_id.as_deref(), Some("WRD-0005"));
    let first_id = out.results[0].id.clone().unwrap();
    r.w.clear_log();
    let fetched = r.shop.hits.lock().unwrap().len();

    // Another image under the same id: a duplicate, known before anything is fetched.
    let again = s
        .save(
            Target::Wardrobe,
            vec![r.item(500, 500, "b").external_id(" WRD-0005 ")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&again), vec![Status::Duplicate]);
    let before = again.results[0].saved_before.as_ref().unwrap();
    assert_eq!(before["matched"], "external_id");
    assert_eq!(before["external_id"], "WRD-0005");
    assert_eq!(before["id"], json!(first_id));
    assert_eq!(r.shop.hits.lock().unwrap().len(), fetched);
    assert!(r.w.writes().is_empty());

    // Unless forced; and the same id elsewhere is not a repeat.
    let forced = s
        .save(
            Target::Wardrobe,
            vec![r.item(500, 500, "b").external_id("WRD-0005")],
            false,
            true,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&forced), vec![Status::Saved]);
    r.w.state.lock().unwrap().folders.push("Summer".into());
    let wish = s
        .save(
            Target::Wishlist {
                folder: "Summer".into(),
            },
            vec![r.item(600, 600, "w").external_id("WRD-0005")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&wish), vec![Status::Saved]);

    // A malformed id is refused, and not said back.
    let bad = s
        .save(
            Target::Wardrobe,
            vec![r.item(700, 700, "c").external_id("WRD 5; DROP TABLE")],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&bad), vec![Status::Skipped]);
    assert!(bad.results[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("external_id must be"));
    assert_eq!(bad.results[0].external_id, None);
    assert_eq!(r.ledger_text().matches(r#""external_id":"WRD-0005""#).count(), 3);
}

#[tokio::test]
async fn the_wardrobe_takes_a_piece_without_a_shop_link() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let out = s
        .save(
            Target::Wardrobe,
            vec![
                ItemIn::url(r.shop.img(400, 400, "a"), None),
                ItemIn::url(r.shop.img(400, 400, "b"), Some("  ".into())),
            ],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved, Status::Saved]);
    assert!(out.results.iter().all(|i| i.shop_link.is_none()));
    let writes = r.w.writes();
    bare_piece_body(&writes[1].body);
    bare_piece_body(&writes[3].body);
    // The fake stores it as Whering does: shop_link null.
    assert_eq!(r.w.state.lock().unwrap().pieces[0]["shop_link"], Value::Null);

    // A wishlist item still needs its page.
    r.w.state.lock().unwrap().folders.push("Summer".into());
    let wish = s
        .save(
            Target::Wishlist {
                folder: "Summer".into(),
            },
            vec![ItemIn::url(r.shop.img(400, 400, "c"), None)],
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&wish), vec![Status::Skipped]);
    assert!(wish.results[0].reason.as_deref().unwrap().contains("needs a shop_link"));
}

#[tokio::test]
async fn dry_run_checks_every_source_and_saves_nothing() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let files = r.files(vec![("a.jpg", "image/jpeg", jpeg(640, 480, "dry"))]);
    let items = vec![
        r.item(400, 400, "u"),
        ItemIn::base64(b64(&png(500, 500, "b")), None).external_id("WRD-0100"),
        ItemIn::file(0, None),
    ];
    let out = s
        .save_with_files(Target::Wardrobe, items, &files, true, false)
        .await
        .unwrap();
    assert!(out.dry_run);
    assert_eq!(statuses(&out), vec![Status::WouldSave; 3]);
    let sources: Vec<_> = out.results.iter().map(|i| i.source).collect();
    assert_eq!(sources, vec![Some("url"), Some("base64"), Some("file")]);
    assert!(out
        .results
        .iter()
        .all(|i| i.image.as_ref().is_some_and(|m| m.sha256.len() == 64) && i.id.is_none()));
    assert!(r.w.api_log().is_empty());
    assert_eq!(s.usage(), (0, 0));
    assert_eq!(r.ledger_text(), "");
    assert!(r.shop.hits.lock().unwrap().iter().any(|h| h.0 == "/files/a.jpg"));
}

/// The reasons of a batch's results, in order (an empty string for a result without one).
fn reasons(out: &BatchOut) -> Vec<&str> {
    out.results.iter().map(|i| i.reason.as_deref().unwrap_or("")).collect()
}

#[tokio::test]
async fn attached_files_by_index_name_or_file_id() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let a = noisy(png(400, 533, "a"), 500);
    let b = noisy(jpeg(640, 480, "b"), 500);
    let c = noisy(png(500, 500, "c"), 500);
    let mut files = r.files(vec![
        ("look.png", "image/png", a.clone()),
        ("IMG_0002.jpg", "image/jpeg", b.clone()),
        ("c1.png", "image/png", c.clone()),
        ("c2.png", "image/png", c.clone()),
    ]);
    // Two attachments with the same name, as when two photos are both called image.png.
    files[2].file_name = Some("image.png".into());
    files[3].file_name = Some("image.png".into());
    let items = vec![
        ItemIn::file(0, None),
        ItemIn::file_named("IMG_0002.jpg", None),
        // By file_id, with stray spaces.
        ItemIn::file_named(" file_c1.png ", None),
        ItemIn::file_named("missing.png", None),
        ItemIn::file_named("image.png", None),
        ItemIn::file_named("/mnt/data/look.png", None),
        ItemIn::file_named("sandbox:/mnt/data/look.png", None),
        ItemIn::file_named("C:\\Users\\me\\look.png", None),
        ItemIn::file_named("~/look.png", None),
        ItemIn::file_named("1", None),
    ];
    let out = s
        .save_with_files(Target::Wardrobe, items, &files, true, false)
        .await
        .unwrap();
    let mut want = vec![Status::WouldSave; 3];
    want.extend([Status::Skipped; 7]);
    assert_eq!(statuses(&out), want, "{out:?}");
    for (res, index, id, bytes) in [
        (&out.results[0], 0, "file_look.png", &a),
        (&out.results[1], 1, "file_IMG_0002.jpg", &b),
        (&out.results[2], 2, "file_c1.png", &c),
    ] {
        let f = res.file.as_ref().unwrap();
        assert_eq!((f.index, f.file_id.as_deref()), (index, Some(id)));
        assert_eq!(res.image.as_ref().unwrap().sha256, sha(bytes));
    }
    assert_eq!(
        out.results[1].file.as_ref().unwrap().file_name.as_deref(),
        Some("IMG_0002.jpg")
    );
    let why = reasons(&out);
    let listed = r#"image_files has 4 files: 0 "look.png", 1 "IMG_0002.jpg", 2 "image.png", 3 "image.png"."#;
    assert!(
        why[3].contains(r#"image_file "missing.png" matches no file_name or file_id"#),
        "{}",
        why[3]
    );
    assert!(
        why[4].contains("matches 2 files of image_files (2, 3)") && why[4].contains("index"),
        "{}",
        why[4]
    );
    for w in &why[3..] {
        assert!(w.contains(listed), "{w}");
    }
    for w in &why[5..9] {
        assert!(w.contains("is a path or a local file"), "{w}");
        assert!(
            w.contains("the server cannot read files on the assistant's side"),
            "{w}"
        );
        assert!(w.contains("Attach the file, or send it as image_base64"), "{w}");
    }
    assert!(why[5].contains(r#""/mnt/data/look.png""#), "{}", why[5]);
    assert!(why[9].contains("an index is given as a number"), "{}", why[9]);
    // A name that matched nothing has no file to describe; it is still a file item.
    assert!(out.results[3..]
        .iter()
        .all(|i| i.file.is_none() && i.source == Some("file")));
    assert!(r.w.api_log().is_empty());

    // Saved for real, the name finds the same bytes as the index.
    let out = s
        .save_with_files(
            Target::Wardrobe,
            vec![ItemIn::file_named("look.png", None)],
            &files,
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::Saved]);
    assert_eq!(r.w.writes()[0].parts[1].len, a.len());
    assert!(r.ledger_text().contains(r#""file_name":"look.png""#));
}

#[tokio::test]
async fn a_name_that_matches_no_file_says_which_there_are() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    // No files at all: say so, and what image_file is for.
    let out = s
        .save(
            Target::Wardrobe,
            vec![ItemIn::file_named("photo.png", None)],
            true,
            false,
        )
        .await
        .unwrap();
    let why = reasons(&out)[0];
    assert!(
        why.contains("image_files is empty") && why.contains("Attach the file"),
        "{why}"
    );
    let out = s
        .save(Target::Wardrobe, vec![ItemIn::file(0, None)], true, false)
        .await
        .unwrap();
    let why = reasons(&out)[0];
    assert!(
        why.contains("out of range") && why.contains("image_files is empty"),
        "{why}"
    );

    // Many files: the first ten, then a count. A long value is not said back.
    let names: Vec<String> = (0..12).map(|i| format!("f{i}.png")).collect();
    let files = r.files(
        names
            .iter()
            .map(|n| (n.as_str(), "image/png", png(400, 400, n)))
            .collect(),
    );
    let long = "x".repeat(500);
    let out = s
        .save_with_files(
            Target::Wardrobe,
            vec![ItemIn::file_named("nope", None), ItemIn::file_named(long.clone(), None)],
            &files,
            true,
            false,
        )
        .await
        .unwrap();
    let why = reasons(&out);
    assert!(why[0].contains("image_files has 12 files: 0 \"f0.png\"") && why[0].contains("9 \"f9.png\", and 2 more."));
    assert!(!why[0].contains("f10.png"), "{}", why[0]);
    assert!(
        why[1].contains("(a value of 500 characters)") && !why[1].contains("xxxxxxxxxx"),
        "{}",
        why[1]
    );
}

#[tokio::test]
async fn sha256_is_checked_against_the_bytes_received() {
    use base64::Engine;
    let r = Rig::new().await;
    let s = r.saver(quick());
    let a = noisy(png(400, 533, "a"), 3000);
    let b = noisy(jpeg(800, 600, "b"), 3000);
    let data = b64(&a);
    // One character changed in the noise: still a PNG of the same size, but other bytes.
    let mut chars = data.clone().into_bytes();
    chars[2000] = if chars[2000] == b'A' { b'B' } else { b'A' };
    let altered = String::from_utf8(chars).unwrap();
    let altered_sha = sha(&base64::engine::general_purpose::STANDARD.decode(&altered).unwrap());
    assert_ne!(altered_sha, sha(&a));
    let files = r.files(vec![("b.jpg", "image/jpeg", b.clone())]);
    // The fake shop's image is a PNG header tagged with its file name.
    let url_sha = sha(&png(400, 400, "400x400-u.png"));
    let zeros = "0".repeat(64);
    let batch = |r: &Rig| {
        vec![
            ItemIn::base64(data.clone(), None).sha256(sha(&a).to_uppercase()),
            ItemIn::base64(altered.clone(), None).sha256(sha(&a)),
            ItemIn::file(0, None).sha256(format!(" {} ", sha(&b))),
            ItemIn::file(0, None).sha256(sha(&a)),
            r.item(400, 400, "u").sha256(url_sha.clone()),
            // Another URL: the same one would be a duplicate before anything is fetched.
            r.item(400, 400, "v").sha256(zeros.clone()),
        ]
    };
    let want = vec![
        Status::WouldSave,
        Status::Skipped,
        Status::WouldSave,
        Status::Skipped,
        Status::WouldSave,
        Status::Skipped,
    ];

    // A dry run checks it too.
    let dry = s
        .save_with_files(Target::Wardrobe, batch(&r), &files, true, false)
        .await
        .unwrap();
    assert_eq!(statuses(&dry), want, "{dry:?}");
    let why = reasons(&dry);
    assert_eq!(
        why[1],
        format!(
            "the bytes received don't match sha256: {} given vs {altered_sha} received; a base64 copy was \
             probably altered; re-encode it or attach the file instead",
            sha(&a)
        )
    );
    assert!(why[3].contains(&sha(&a)) && why[3].contains(&sha(&b)) && why[3].contains("not the file that was hashed"));
    let v_sha = sha(&png(400, 400, "400x400-v.png"));
    assert!(why[5].contains(&zeros) && why[5].contains(&v_sha) && why[5].contains("the URL serves other bytes"));
    // What was received is described, so a cut-off copy shows in its byte count.
    assert_eq!(dry.results[1].image.as_ref().unwrap().sha256, altered_sha);
    assert!(r.w.api_log().is_empty());

    // For real: the matches are saved, the mismatches are not, and nothing is said back of the data.
    let out = s
        .save_with_files(Target::Wardrobe, batch(&r), &files, false, false)
        .await
        .unwrap();
    let want: Vec<Status> = want
        .into_iter()
        .map(|w| if w == Status::WouldSave { Status::Saved } else { w })
        .collect();
    assert_eq!(statuses(&out), want, "{out:?}");
    assert_eq!(r.w.writes().len(), 6);
    let said = serde_json::to_string(&out).unwrap() + &serde_json::to_string(&dry).unwrap();
    assert!(!shares_40_chars(&said, &data) && !shares_40_chars(&said, &altered));

    // The ledger records the computed hash, as before, and only for what was saved.
    let kept = r.ledger_text();
    assert_eq!(kept.lines().count(), 3, "{kept}");
    for h in [sha(&a), sha(&b), url_sha] {
        assert!(kept.contains(&format!(r#""sha256":"{h}""#)), "{kept}");
    }
    assert!(!kept.contains(&zeros) && !kept.contains(&altered_sha));
}

#[tokio::test]
async fn a_malformed_sha256_is_refused() {
    let r = Rig::new().await;
    let s = r.saver(quick());
    let data = b64(&noisy(png(400, 400, "m"), 600));
    let items: Vec<ItemIn> = ["abc".to_string(), "g".repeat(64), "a".repeat(65), data.clone()]
        .into_iter()
        .map(|h| ItemIn::base64(data.clone(), None).sha256(h))
        .collect();
    let out = s.save(Target::Wardrobe, items, true, false).await.unwrap();
    assert_eq!(statuses(&out), vec![Status::Skipped; 4]);
    assert!(reasons(&out)
        .iter()
        .all(|w| w.starts_with("sha256 must be the SHA-256")));
    // Refused before decoding: no image is described, and the value is not said back.
    assert!(out.results.iter().all(|i| i.image.is_none()));
    assert!(!shares_40_chars(&serde_json::to_string(&out).unwrap(), &data));
    // Blank is the same as absent.
    let out = s
        .save(
            Target::Wardrobe,
            vec![ItemIn::base64(data, None).sha256("  ")],
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(statuses(&out), vec![Status::WouldSave]);
}
