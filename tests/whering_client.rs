//! Every Whering call, as the fake saw it: the extension's method, path, query and body, byte for
//! byte, with only `Authorization` added and no browser headers faked.

mod common;

use common::*;
use wardrobe_mcp::extension::Destination;
use wardrobe_mcp::firebase::{self, LinkError};
use wardrobe_mcp::whering::WheringError;

fn bearer(s: &Seen) -> bool {
    s.authorization
        .as_deref()
        .is_some_and(|a| a.starts_with("Bearer ") && a.len() > 40)
}

#[tokio::test]
async fn link_is_the_extension_handoff() {
    let w = FakeWhering::start().await;
    let url = format!("chrome-extension://kjdgcemdlnbdohbcmnamlnnfkjoijfol/index.html?authCode={GOOD_CODE}");
    let code = firebase::parse_auth_code(&url).unwrap();
    let linked = firebase::link(&w.endpoints(), &code).await.unwrap();
    // The uid comes from the ID token: the sign-in answer has no localId.
    assert_eq!(linked.uid, UID);
    assert_eq!(linked.refresh_token, REFRESH);
    assert_eq!(linked.first_name.as_deref(), Some("Tess"));

    let log = w.log();
    let paths: Vec<(&str, &str)> = log.iter().map(|s| (s.method.as_str(), s.path.as_str())).collect();
    assert_eq!(
        paths,
        vec![
            ("POST", "app/v1/auth/exchange-auth-code"),
            ("POST", "idt/v1/accounts:signInWithCustomToken"),
            ("GET", &*format!("app/v1/users/{UID}")),
        ]
    );
    // exchangeAuthCodeForFirebaseToken: JSON, and no token yet.
    assert_eq!(log[0].body, format!(r#"{{"auth_code":"{GOOD_CODE}"}}"#));
    assert_eq!(log[0].content_type.as_deref(), Some("application/json"));
    assert_eq!(log[0].authorization, None);
    assert_eq!(log[1].query.as_deref(), Some(&*format!("key={API_KEY}")));
    assert_eq!(log[1].body, r#"{"token":"custom-token-1","returnSecureToken":true}"#);
    assert!(bearer(&log[2]));
}

#[tokio::test]
async fn a_refused_code_says_so() {
    let w = FakeWhering::start().await;
    let err = firebase::link(&w.endpoints(), "ffffffffffffffffffffffff")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, LinkError::Revoked(m) if m.contains("Invalid or expired auth code")),
        "{err}"
    );
    assert_eq!(w.log().len(), 1);
}

#[tokio::test]
async fn tokens_are_cached_and_refreshed_like_the_sdk() {
    let w = FakeWhering::start().await;
    let s = w.session();
    let a = s.token().await.unwrap();
    let b = s.token().await.unwrap();
    assert_eq!(a.id_token, b.id_token);
    assert_eq!(a.uid, UID);
    assert_eq!(w.count("st/v1/token"), 1);
    let refresh = &w.log()[0];
    assert_eq!(
        refresh.body,
        format!("grant_type=refresh_token&refresh_token={REFRESH}")
    );
    assert_eq!(refresh.query.as_deref(), Some(&*format!("key={API_KEY}")));

    w.state.lock().unwrap().revoked = true;
    s.invalidate().await;
    let err = s.token().await.unwrap_err();
    assert_eq!(err, LinkError::Revoked("TOKEN_EXPIRED".into()));
}

#[tokio::test]
async fn reads_match_the_extension() {
    let w = FakeWhering::start().await;
    {
        let mut st = w.state.lock().unwrap();
        st.folders = (1..=12).map(|i| format!("Folder {i}")).collect();
        st.moodboards = vec![("mb1".into(), "Summer".into())];
    }
    let c = w.whering();
    let me = c.user_by_id(&c.uid().await.unwrap()).await.unwrap();
    assert_eq!(me["first_name"], "Tess");
    let p0 = c.get_wishlist_folders(0, 10).await.unwrap();
    assert_eq!((p0.items.len(), p0.end), (10, false));
    let p1 = c.get_wishlist_folders(1, 10).await.unwrap();
    assert_eq!((p1.items.len(), p1.end), (2, true));
    let boards = c.get_moodboards(0, 10).await.unwrap();
    assert_eq!(boards.items[0]["id"], "mb1");

    let api = w.api_log();
    assert_eq!(api[0].path, format!("app/v1/users/{UID}"));
    // URLSearchParams({page, limit, userId}), in that order.
    assert_eq!(api[1].path, "app/v1/wishlists/folders");
    assert_eq!(api[1].query.as_deref(), Some(&*format!("page=0&limit=10&userId={UID}")));
    assert_eq!(api[2].query.as_deref(), Some(&*format!("page=1&limit=10&userId={UID}")));
    assert_eq!(api[3].path, "app/v1/moodboards");
    assert_eq!(api[3].query.as_deref(), Some(&*format!("page=0&limit=10&userId={UID}")));
    for s in &api {
        assert!(bearer(s), "{s:?}");
        // Nothing a browser adds is faked.
        assert_eq!(s.origin, None);
        assert_eq!(s.user_agent, None);
    }
}

#[tokio::test]
async fn writes_match_the_extension() {
    let w = FakeWhering::start().await;
    let c = w.whering();
    let img = c
        .upload_single_image(Destination::Wardrobe, png(400, 533, "x"), "image/avif")
        .await
        .unwrap();
    assert!(img.starts_with("https://firebasestorage.example/"));
    let piece = c.create_piece(&img, Some("https://shop.example/p?c=1")).await.unwrap();
    assert_eq!(piece["privacy"], "public");
    c.create_wishlist_folder("Summer").await.unwrap();
    c.create_wishlist_item("Summer", "https://shop.example/p", &img)
        .await
        .unwrap();
    let mb = c.create_moodboard("Fits").await.unwrap();
    c.update_moodboard(mb["id"].as_str().unwrap(), &img).await.unwrap();
    for (d, rt) in [
        (Destination::Wishlist, "wishlist"),
        (Destination::Moodboard, "moodboard"),
    ] {
        c.upload_single_image(d, png(300, 300, rt), "image/png").await.unwrap();
    }

    let writes = w.writes();
    let shape: Vec<(&str, &str)> = writes.iter().map(|s| (s.method.as_str(), s.path.as_str())).collect();
    let mb_path = format!("app/v1/moodboards/{}", mb["id"].as_str().unwrap());
    assert_eq!(
        shape,
        vec![
            ("POST", "app/v1/bucket/image"),
            ("POST", "app/v1/piece"),
            ("POST", "app/v1/wishlists/folders"),
            ("POST", "app/v1/wishlists/items"),
            ("POST", "app/v1/moodboards"),
            ("PATCH", mb_path.as_str()),
            ("POST", "app/v1/bucket/image"),
            ("POST", "app/v1/bucket/image"),
        ]
    );
    // uploadSingleImage: resource_type, then the file as a Blob named "blob" with its own type.
    let up = &writes[0];
    assert!(up
        .content_type
        .as_deref()
        .unwrap()
        .starts_with("multipart/form-data; boundary="));
    assert_eq!(up.parts[0].name, "resource_type");
    assert_eq!(up.parts[0].text.as_deref(), Some("piece"));
    assert_eq!(up.parts[1].name, "file");
    assert_eq!(up.parts[1].filename.as_deref(), Some("blob"));
    assert_eq!(up.parts[1].content_type.as_deref(), Some("image/avif"));
    assert_eq!(up.parts[1].len, png(400, 533, "x").len());
    assert_eq!(writes[6].parts[0].text.as_deref(), Some("wishlist"));
    assert_eq!(writes[7].parts[0].text.as_deref(), Some("moodboard"));
    // The JSON bodies, as JSON.stringify writes them.
    let bodies: Vec<&str> = writes.iter().map(|s| s.body.as_str()).collect();
    assert_eq!(
        bodies[1],
        format!(r#"{{"image_url":"{img}","shop_link":"https://shop.example/p?c=1"}}"#)
    );
    assert_eq!(bodies[2], r#"{"folder_name":"Summer","items_to_add":[]}"#);
    assert_eq!(
        bodies[3],
        format!(r#"{{"folders":["Summer"],"url":"https://shop.example/p","image_url":"{img}"}}"#)
    );
    assert_eq!(bodies[4], r#"{"name":"Fits","imageUrls":[]}"#);
    assert_eq!(bodies[5], format!(r#"{{"imagesToAdd":["{img}"]}}"#));
    for s in writes.iter().filter(|s| s.parts.is_empty()) {
        assert_eq!(s.content_type.as_deref(), Some("application/json"), "{s:?}");
    }
    for s in &writes {
        assert!(bearer(s));
        assert_eq!((s.origin.as_deref(), s.user_agent.as_deref()), (None, None));
    }
}

#[tokio::test]
async fn errors_carry_whering_s_message() {
    let w = FakeWhering::start().await;
    let c = w.whering();
    w.state.lock().unwrap().fail_next = Some((422, "Invalid image".into()));
    let err = c
        .create_piece("https://x/y.png", Some("https://shop/p"))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        WheringError::Api {
            status: 422,
            message: "Invalid image".into()
        }
    );
    let err = c.update_moodboard("../users/x", "https://x/y.png").await.unwrap_err();
    assert!(matches!(err, WheringError::Invalid(_)));
    assert!(!w.writes().iter().any(|s| s.method == "PATCH"));
    let err = c.get_piece("../users/x").await.unwrap_err();
    assert!(
        matches!(&err, WheringError::Invalid(m) if !m.contains("users")),
        "{err}"
    );
    let err = c.list_pieces(0, "price-desc", None).await.unwrap_err();
    assert!(matches!(err, WheringError::Invalid(_)));
    assert!(w.api_log().iter().all(|s| s.method != "GET"));
    // A piece Whering does not have.
    let err = c.get_piece("nope").await.unwrap_err();
    assert!(matches!(err, WheringError::Api { status: 404, .. }), "{err}");
}

#[tokio::test]
async fn a_piece_without_a_shop_link() {
    let w = FakeWhering::start().await;
    let c = w.whering();
    let img = c
        .upload_single_image(Destination::Wardrobe, png(400, 533, "x"), "image/png")
        .await
        .unwrap();
    let piece = c.create_piece(&img, None).await.unwrap();
    assert_eq!(piece["shop_link"], serde_json::Value::Null);
    let writes = w.writes();
    // No shop_link key at all, not "shop_link": null or "".
    assert_eq!(writes[1].body, format!(r#"{{"image_url":"{img}"}}"#));
    assert_eq!(writes[1].content_type.as_deref(), Some("application/json"));
}

#[tokio::test]
async fn wardrobe_reads_match_the_web_app() {
    let w = FakeWhering::start().await;
    for i in 0..14 {
        w.add_piece(piece(
            &format!("hand{i}"),
            1_767_052_800_000 + i,
            &format!("https://firebasestorage.example/o/h{i}.png"),
            serde_json::Value::Null,
        ));
    }
    let c = w.whering();
    let p0 = c.list_pieces(0, "createdAt-desc", None).await.unwrap();
    assert_eq!(p0["pieces"].as_array().unwrap().len(), 12);
    assert_eq!(p0["pieces"][0]["id"], "hand13");
    assert_eq!(p0["end"], false);
    let p1 = c.list_pieces(1, "createdAt-asc", Some("")).await.unwrap();
    assert_eq!(p1["pieces"].as_array().unwrap().len(), 2);
    c.list_pieces(0, "wornCount-desc", Some("white tee & co"))
        .await
        .unwrap();
    let one = c.get_piece("hand3").await.unwrap();
    assert_eq!(one["image_url"], "https://firebasestorage.example/o/h3.png");

    let api = w.api_log();
    let reads: Vec<(&str, &str, Option<&str>)> = api
        .iter()
        .map(|s| (s.method.as_str(), s.path.as_str(), s.query.as_deref()))
        .collect();
    let common = "onlyFavourite=false&detailed=true&generateMetadata=true";
    assert_eq!(
        reads,
        vec![
            (
                "GET",
                "app/v1/piece",
                Some(&*format!("page=0&limit=12&userId={UID}&sort=createdAt-desc&{common}"))
            ),
            // An empty search is left out, as the web app leaves out empty filters.
            (
                "GET",
                "app/v1/piece",
                Some(&*format!("page=1&limit=12&userId={UID}&sort=createdAt-asc&{common}"))
            ),
            (
                "GET",
                "app/v1/piece",
                Some(&*format!(
                    "page=0&limit=12&userId={UID}&sort=wornCount-desc&{common}&search=white+tee+%26+co"
                ))
            ),
            ("GET", "app/v1/piece/hand3", Some(&*format!("userId={UID}"))),
        ]
    );
    for s in &api {
        assert!(bearer(s), "{s:?}");
        assert_eq!((s.origin.as_deref(), s.user_agent.as_deref()), (None, None));
        assert_eq!(s.body, "");
    }
}
