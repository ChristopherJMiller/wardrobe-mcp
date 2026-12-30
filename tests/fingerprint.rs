//! The drift check, on a synthetic extension; the pin against the code that implements it; and,
//! when `WHERING_EXTENSION_CRX` or `WHERING_EXTENSION_DIR` is set, the pin against the real one.

use std::collections::BTreeSet;
use std::path::Path;

use wardrobe_mcp::extension;
use wardrobe_mcp::fingerprint::{ExtensionFiles, Fingerprint};

fn sample() -> Fingerprint {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample-extension");
    Fingerprint::extract(&ExtensionFiles::from_dir(&dir).unwrap()).unwrap()
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn keys(v: &[&str]) -> BTreeSet<Vec<String>> {
    BTreeSet::from([v.iter().map(|s| s.to_string()).collect()])
}

#[test]
fn reads_a_minified_extension() {
    let fp = sample();
    assert_eq!(fp.version, "9.9.9");
    assert_eq!(fp.api_base, "https://api.sample.test/v9/");
    assert_eq!(fp.firebase["apiKey"], "AIzaTestKey");
    assert_eq!(fp.firebase["authDomain"], "sample.firebaseapp.com");
    assert_eq!(fp.firebase["projectId"], "sample");
    assert_eq!(
        fp.client_methods,
        vec![
            "constructor",
            "url",
            "fetch",
            "profile",
            "swap",
            "addPiece",
            "addToBoard",
            "lists"
        ]
    );
    // The class's literals, with template expressions (even one holding a regex with a backtick and
    // braces) folded to `${}`; nothing from the decoy class before it.
    assert_eq!(
        fp.client_strings,
        set(&[
            "Bearer ${}",
            "users/${}",
            "auth/exchange-auth-code",
            "POST",
            "piece",
            "moodboards/${}",
            "PATCH",
            "moodboards?",
        ])
    );
    assert_eq!(
        fp.client_keys,
        set(&[
            "Authorization",
            "headers",
            "method",
            "body",
            "auth_code",
            "page",
            "limit",
            "userId"
        ])
    );
    assert_eq!(fp.call_sites.len(), 3, "{:?}", fp.call_sites);
    assert_eq!(fp.call_sites["addPiece"], keys(&["...", "image_url", "shop_link"]));
    assert_eq!(fp.call_sites["addToBoard"], keys(&["imagesToAdd"]));
    assert_eq!(fp.call_sites["lists"], keys(&["limit", "page", "userId"]));
    assert_eq!(fp.image_accept, "image/png,image/*;q=0.5");
    assert_eq!(fp.min_image_side, 300);
    assert_eq!(fp.list_page_size, 25);
}

#[test]
fn a_changed_call_shows_in_the_diff() {
    let pinned = sample();
    assert!(pinned.diff(&pinned).is_empty());
    let mut live = pinned.clone();
    live.client_strings.remove("piece");
    live.client_strings.insert("pieces/v2".into());
    live.call_sites
        .insert("addPiece".into(), keys(&["image_url", "shop_url"]));
    live.version = "10.0.0".into();
    let diff = live.diff(&pinned);
    assert_eq!(diff.len(), 3, "{diff:?}");
    assert!(diff
        .iter()
        .any(|l| l.starts_with("client_strings: removed [\"pieces/v2\"], added [\"piece\"]")));
    assert!(diff.iter().any(|l| l.starts_with("call_sites.addPiece:")));
    assert!(diff.iter().any(|l| l == "version: was \"10.0.0\", now \"9.9.9\""));
}

/// The pin agrees with the constants and request bodies this server is written against.
#[test]
fn the_pin_matches_the_implementation() {
    let pin: Fingerprint = serde_json::from_str(include_str!("../extension/fingerprint.json")).unwrap();
    assert_eq!(pin.version, extension::EXTENSION_VERSION);
    assert_eq!(pin.api_base, extension::API_BASE);
    assert_eq!(pin.firebase["apiKey"], extension::FIREBASE_API_KEY);
    assert_eq!(pin.firebase["projectId"], extension::FIREBASE_PROJECT);
    assert_eq!(pin.image_accept, extension::IMAGE_ACCEPT);
    assert_eq!(pin.min_image_side, extension::MIN_IMAGE_SIDE);
    assert_eq!(pin.list_page_size, extension::LIST_PAGE_SIZE);
    for path in [
        "auth/exchange-auth-code",
        "users/${}",
        "wishlists/folders",
        "wishlists/items",
        "moodboards",
        "moodboards/${}",
        "bucket/image",
        "piece",
        "resource_type",
        "file",
        "POST",
        "PATCH",
    ] {
        assert!(pin.client_strings.contains(path), "{path}");
    }
    for k in ["auth_code", "page", "limit", "userId", "Authorization"] {
        assert!(pin.client_keys.contains(k), "{k}");
    }
    // The bodies src/whering.rs sends.
    assert_eq!(pin.call_sites["createPiece"], keys(&["image_url", "shop_link"]));
    assert_eq!(
        pin.call_sites["createWishlistItem"],
        keys(&["folders", "image_url", "url"])
    );
    assert_eq!(
        pin.call_sites["createWishlistFolder"],
        keys(&["folder_name", "items_to_add"])
    );
    assert_eq!(pin.call_sites["createMoodboard"], keys(&["imageUrls", "name"]));
    assert_eq!(pin.call_sites["updateMoodboard"], keys(&["imagesToAdd"]));
    assert_eq!(pin.call_sites["uploadSingleImage"], keys(&["file", "resource_type"]));
}

/// Against the real extension, when one is at hand (the weekly drift job uses the binary instead).
#[test]
fn the_pin_matches_the_real_extension() {
    let files = if let Ok(crx) = std::env::var("WHERING_EXTENSION_CRX") {
        ExtensionFiles::from_crx(&std::fs::read(crx).unwrap()).unwrap()
    } else if let Ok(dir) = std::env::var("WHERING_EXTENSION_DIR") {
        ExtensionFiles::from_dir(Path::new(&dir)).unwrap()
    } else {
        eprintln!("skipped: set WHERING_EXTENSION_CRX or WHERING_EXTENSION_DIR");
        return;
    };
    let pin: Fingerprint = serde_json::from_str(include_str!("../extension/fingerprint.json")).unwrap();
    let live = Fingerprint::extract(&files).unwrap();
    assert!(pin.diff(&live).is_empty(), "{:#?}", pin.diff(&live));
}
