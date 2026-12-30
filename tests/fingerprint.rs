//! The drift check, on a synthetic extension; the pin against the code that implements it; and,
//! when `WHERING_EXTENSION_CRX` or `WHERING_EXTENSION_DIR` is set, the pin against the real one.

use std::collections::BTreeSet;
use std::path::Path;

use wardrobe_mcp::extension::{self, IMPLEMENTED_METHODS};
use wardrobe_mcp::fingerprint::{Drift, ExtensionFiles, Fingerprint, MethodPrint};

/// What the drift tests treat as implemented in the sample: `addToBoard` and `lists` are outside.
const SAMPLE_IMPLEMENTED: &[&str] = &["constructor", "url", "fetch", "profile", "swap", "addPiece"];

fn sample() -> Fingerprint {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample-extension");
    Fingerprint::extract(&ExtensionFiles::from_dir(&dir).unwrap()).unwrap()
}

fn pin() -> Fingerprint {
    serde_json::from_str(include_str!("../extension/fingerprint.json")).unwrap()
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn keys(v: &[&str]) -> BTreeSet<Vec<String>> {
    BTreeSet::from([v.iter().map(|s| s.to_string()).collect()])
}

fn print(strings: &[&str], keys: &[&str]) -> MethodPrint {
    MethodPrint {
        strings: set(strings),
        keys: set(keys),
        ..MethodPrint::default()
    }
}

/// The JSON body helper's contribution (`...$t(e)` in the extension, `...jb(t)` in the sample).
fn json_body(mut p: MethodPrint) -> MethodPrint {
    p.helper_strings = set(&["Content-Type", "application/json"]);
    p.helper_keys = set(&["Content-Type", "body", "headers"]);
    p
}

/// A change to a fingerprint, for the table of drift cases.
type Change = Box<dyn Fn(&mut Fingerprint)>;

fn surface_lines(d: &Drift) -> Vec<String> {
    match d {
        Drift::Implemented { surface, .. } => surface.clone(),
        other => panic!("expected an implemented-surface drift, got {other:?}"),
    }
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
    // Per method, with template expressions (even one holding a regex with a backtick and braces)
    // folded to `${}`, and nothing from the decoy class before it.
    let m = &fp.methods;
    assert_eq!(m.len(), 8, "{m:?}");
    assert_eq!(m["constructor"], print(&["Bearer ${}"], &["Authorization"]));
    assert_eq!(m["url"], print(&[], &[]));
    assert_eq!(m["fetch"], print(&[], &["headers"]));
    assert_eq!(m["profile"], print(&["users/${}"], &[]));
    assert_eq!(
        m["swap"],
        print(&["auth/exchange-auth-code", "POST"], &["method", "body", "auth_code"])
    );
    // addPiece's body comes from a module-level helper; its strings and keys are folded in.
    assert_eq!(m["addPiece"], json_body(print(&["piece", "POST"], &["method"])));
    assert_eq!(
        m["addToBoard"],
        print(&["moodboards/${}", "PATCH"], &["method", "body"])
    );
    assert_eq!(m["lists"], print(&["moodboards?"], &["page", "limit", "userId"]));
    assert_eq!(fp.call_sites.len(), 3, "{:?}", fp.call_sites);
    assert_eq!(fp.call_sites["addPiece"], keys(&["...", "image_url", "shop_link"]));
    assert_eq!(fp.call_sites["addToBoard"], keys(&["imagesToAdd"]));
    assert_eq!(fp.call_sites["lists"], keys(&["limit", "page", "userId"]));
    assert_eq!(fp.image_accept, "image/png,image/*;q=0.5");
    assert_eq!(fp.min_image_side, 300);
    assert_eq!(fp.list_page_size, 25);
}

#[test]
fn the_diff_names_each_changed_value() {
    let pinned = sample();
    assert!(pinned.diff(&pinned).is_empty());
    let mut live = pinned.clone();
    let p = live.methods.get_mut("addPiece").unwrap();
    p.strings.remove("piece");
    p.strings.insert("pieces/v2".into());
    live.call_sites
        .insert("addPiece".into(), keys(&["image_url", "shop_url"]));
    live.version = "10.0.0".into();
    live.methods.remove("profile");
    let diff = pinned.diff(&live);
    assert_eq!(diff.len(), 4, "{diff:#?}");
    assert!(diff.contains(&r#"methods.addPiece.strings: removed ["piece"], added ["pieces/v2"]"#.to_string()));
    assert!(diff.iter().any(|l| l.starts_with("call_sites.addPiece: removed")));
    assert!(diff.iter().any(|l| l.starts_with("methods.profile: removed (was")));
    assert!(diff.contains(&r#"version: was "9.9.9", now "10.0.0""#.to_string()));
}

#[test]
fn drift_outside_the_implemented_calls() {
    let pinned = sample();
    assert_eq!(pinned.drift(&pinned, SAMPLE_IMPLEMENTED), Drift::None);

    let mut v = pinned.clone();
    v.version = "9.9.10".into();
    assert_eq!(
        pinned.drift(&v, SAMPLE_IMPLEMENTED),
        Drift::Outside(vec![r#"version: was "9.9.9", now "9.9.10""#.into()])
    );

    let mut changed = pinned.clone();
    changed
        .methods
        .get_mut("addToBoard")
        .unwrap()
        .strings
        .insert("PUT".into());
    assert!(matches!(pinned.drift(&changed, SAMPLE_IMPLEMENTED), Drift::Outside(l) if l.len() == 1));

    let mut added = pinned.clone();
    added.client_methods.push("share".into());
    added.methods.insert("share".into(), print(&["share"], &["method"]));
    assert!(matches!(pinned.drift(&added, SAMPLE_IMPLEMENTED), Drift::Outside(l) if l.len() == 2));

    let mut site = pinned.clone();
    site.call_sites.insert("lists".into(), keys(&["limit", "page", "user"]));
    assert!(matches!(pinned.drift(&site, SAMPLE_IMPLEMENTED), Drift::Outside(_)));
}

#[test]
fn drift_in_the_implemented_calls() {
    let pinned = sample();
    let cases: Vec<(&str, Change)> = vec![
        (
            "methods.addPiece.strings",
            Box::new(|f| {
                f.methods.get_mut("addPiece").unwrap().strings.insert("PUT".into());
            }),
        ),
        (
            "methods.swap.keys",
            Box::new(|f| {
                f.methods.get_mut("swap").unwrap().keys.insert("code".into());
            }),
        ),
        (
            "methods.addPiece.helper_keys",
            Box::new(|f| {
                let p = f.methods.get_mut("addPiece").unwrap();
                p.helper_keys.remove("body");
                p.helper_keys.insert("form".into());
            }),
        ),
        (
            "methods.profile",
            Box::new(|f| {
                f.methods.remove("profile");
                f.client_methods.retain(|m| m != "profile");
            }),
        ),
        (
            "call_sites.addPiece",
            Box::new(|f| {
                f.call_sites.insert("addPiece".into(), keys(&["image", "shop_link"]));
            }),
        ),
        ("image_accept", Box::new(|f| f.image_accept = "image/*".into())),
        (
            "firebase.projectId",
            Box::new(|f| {
                f.firebase.insert("projectId".into(), "other".into());
            }),
        ),
    ];
    for (path, change) in cases {
        let mut live = pinned.clone();
        live.version = "10.0.0".into();
        change(&mut live);
        let drift = pinned.drift(&live, SAMPLE_IMPLEMENTED);
        let surface = surface_lines(&drift);
        assert!(surface.iter().any(|l| l.starts_with(path)), "{path}: {surface:#?}");
        // The surface leaves the version out; the full list keeps it.
        assert!(!surface.iter().any(|l| l.starts_with("version")), "{surface:#?}");
        let Drift::Implemented { all, .. } = drift else {
            unreachable!()
        };
        assert!(all.iter().any(|l| l.starts_with("version")), "{all:#?}");
    }
}

/// The pin, as read from extension 3.0.5, agrees with the constants and requests this server is
/// written against. Each implemented method's print is spelled out: a change here is a change to
/// a call `src/whering.rs` or `src/firebase.rs` makes.
#[test]
fn the_pin_matches_the_implementation() {
    let pin = pin();
    assert_eq!(pin.version, extension::pinned_version());
    assert_eq!(pin.api_base, extension::API_BASE);
    assert_eq!(pin.firebase["apiKey"], extension::FIREBASE_API_KEY);
    assert_eq!(pin.firebase["projectId"], extension::FIREBASE_PROJECT);
    assert_eq!(pin.image_accept, extension::IMAGE_ACCEPT);
    assert_eq!(pin.min_image_side, extension::MIN_IMAGE_SIDE);
    assert_eq!(pin.list_page_size, extension::LIST_PAGE_SIZE);
    for m in IMPLEMENTED_METHODS {
        assert!(
            pin.client_methods.iter().any(|c| c == m),
            "{m} is not in the pinned class"
        );
        assert!(pin.methods.contains_key(*m), "{m} has no print");
    }

    let expect = |name: &str, want: MethodPrint| assert_eq!(pin.methods[name], want, "{name}");
    // Authorization: Bearer <ID token>, added for every call.
    expect("constructor", print(&["Bearer ${}", "headers"], &["Authorization"]));
    expect("url", print(&[], &[]));
    expect("fetch", print(&["object", "string"], &["headers"]));
    expect("userByID", print(&["users/${}"], &[]));
    expect(
        "exchangeAuthCodeForFirebaseToken",
        json_body(print(
            &[
                "POST",
                "Unexpected response from auth code exchange endpoint",
                "auth/exchange-auth-code",
                "object",
                "string",
            ],
            &["auth_code", "method"],
        )),
    );
    // GET with ?page&limit&userId.
    expect(
        "getWishlistFolders",
        print(&["wishlists/folders"], &["limit", "page", "userId"]),
    );
    expect("getMoodboards", print(&["moodboards"], &["limit", "page", "userId"]));
    // JSON bodies, through the helper.
    expect(
        "createMoodboard",
        json_body(print(&["POST", "moodboards"], &["method"])),
    );
    expect(
        "updateMoodboard",
        json_body(print(&["PATCH", "moodboards/${}"], &["method"])),
    );
    expect(
        "createWishlistFolder",
        json_body(print(&["POST", "wishlists/folders"], &["method"])),
    );
    expect(
        "createWishlistItem",
        json_body(print(&["POST", "wishlists/items"], &["method"])),
    );
    expect("createPiece", json_body(print(&["POST", "piece"], &["method"])));
    // Multipart: resource_type, then file. No JSON helper.
    expect(
        "uploadSingleImage",
        print(
            &["POST", "base64", "bucket/image", "file", "resource_type", "url"],
            &["body", "method"],
        ),
    );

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

/// The pin regenerates from the built-in copy unchanged (what the drift job's re-pin writes).
#[test]
fn the_built_in_pin_is_the_file() {
    let built_in: Fingerprint = serde_json::from_str(extension::PIN).unwrap();
    assert!(built_in.diff(&pin()).is_empty());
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
    let live = Fingerprint::extract(&files).unwrap();
    assert_eq!(pin().drift(&live, IMPLEMENTED_METHODS), Drift::None);
}
