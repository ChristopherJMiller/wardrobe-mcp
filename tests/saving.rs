//! Batches: the extension's single-item flow repeated, at a pace, within caps, without repeats.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use wardrobe_mcp::images::ImageFetcher;
use wardrobe_mcp::ledger::{Action, Ledger};
use wardrobe_mcp::metrics::Metrics;
use wardrobe_mcp::saver::{BatchOut, ItemIn, Limits, Saver, Status, Target};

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
        ItemIn {
            image_url: self.shop.img(w, h, tag),
            shop_link: Some(self.shop.page()),
        }
    }
}

fn statuses(out: &BatchOut) -> Vec<Status> {
    out.results.iter().map(|r| r.status).collect()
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
    moved.image_url = format!("{}?cachebust=1", moved.image_url);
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
        ItemIn {
            image_url: format!("{base}/img/logo.svg"),
            shop_link: Some(r.shop.page()),
        },
        ItemIn {
            image_url: format!("{base}/img/page.html"),
            shop_link: Some(r.shop.page()),
        },
        ItemIn {
            image_url: format!("{base}/img/missing"),
            shop_link: Some(r.shop.page()),
        },
        ItemIn {
            image_url: r.shop.img(400, 400, "noshop"),
            shop_link: None,
        },
        ItemIn {
            image_url: "http://10.0.0.1/a.png".into(),
            shop_link: Some(r.shop.page()),
        },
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
            vec![ItemIn {
                image_url: r.shop.img(500, 500, "m"),
                shop_link: None,
            }],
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
