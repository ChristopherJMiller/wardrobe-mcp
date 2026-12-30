//! Reading a product page for the images you could save from it: what you would hover over.
//!
//! Best effort. Many retailers refuse a server's fetch (403, 429, a bot check); that is reported
//! as `blocked`, never retried, and never worked around by pretending to be a browser. The save
//! tools take image URLs directly, so an assistant that can see the page can pass them itself.
//!
//! No Whering call is made here.

use std::time::Duration;

use scraper::{Html, Selector};
use serde::Serialize;
use serde_json::Value as Json;
use url::Url;

use crate::extension::MIN_IMAGE_SIDE;
use crate::netguard;

const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_CANDIDATES: usize = 20;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Candidate {
    pub image_url: String,
    /// Where it was found: `og:image`, `twitter:image`, `json-ld`, `image_src` or `img`.
    pub found_in: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProductPage {
    /// The page as asked for: the extension's shop link for an image that is not inside a link.
    pub shop_link: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub images: Vec<Candidate>,
    /// Why the page could not be read, when it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
}

pub struct PageReader {
    http: reqwest::Client,
    allow_loopback: bool,
}

impl PageReader {
    pub fn new(user_agent: &str) -> Self {
        Self::build(user_agent, false)
    }

    /// For tests: lets 127.0.0.1 through.
    pub fn for_tests() -> Self {
        Self::build("wardrobe-mcp-tests", true)
    }

    fn build(user_agent: &str, allow_loopback: bool) -> Self {
        PageReader {
            http: netguard::client(user_agent, Duration::from_secs(20), allow_loopback),
            allow_loopback,
        }
    }

    pub async fn read(&self, raw: &str) -> Result<ProductPage, String> {
        let url = Url::parse(raw.trim()).map_err(|e| format!("not a URL: {e}"))?;
        netguard::check_url(&url, self.allow_loopback)?;
        let blocked = |why: String| ProductPage {
            shop_link: url.to_string(),
            title: None,
            images: Vec::new(),
            blocked: Some(why),
        };
        let mut resp = match self
            .http
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return Ok(blocked(format!("the page could not be fetched: {}", e.without_url()))),
        };
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            return Ok(blocked(format!(
                "the retailer answered HTTP {status} to a server's request; open the page yourself and pass the image URLs"
            )));
        }
        let final_url = resp.url().clone();
        let mut bytes = Vec::new();
        while let Ok(Some(chunk)) = resp.chunk().await {
            if bytes.len() + chunk.len() > MAX_PAGE_BYTES {
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        let html = String::from_utf8_lossy(&bytes).into_owned();
        if looks_like_a_bot_check(&html) {
            return Ok(blocked(
                "the retailer served a bot check instead of the page; open it yourself and pass the image URLs".into(),
            ));
        }
        Ok(parse(&html, &final_url, url.as_str()))
    }
}

fn looks_like_a_bot_check(html: &str) -> bool {
    if html.len() > 20_000 {
        return false;
    }
    let lower = html.to_ascii_lowercase();
    [
        "captcha",
        "are you a robot",
        "access denied",
        "challenge-platform",
        "cf-chl",
        "_incapsula_",
        "verify you are human",
        "request unsuccessful",
        "enable javascript and cookies",
    ]
    .iter()
    .any(|m| lower.contains(m))
}

/// The candidates on a page: social and structured-data images first (they are the product
/// photos retailers choose), then large `<img>`s.
pub fn parse(html: &str, base: &Url, shop_link: &str) -> ProductPage {
    let doc = Html::parse_document(html);
    let sel = |s: &str| Selector::parse(s).expect("static selector");
    let mut out: Vec<Candidate> = Vec::new();
    let mut push = |raw: &str, found_in: &'static str, width: Option<u32>, alt: Option<String>| {
        let Some(u) = absolute(base, raw) else { return };
        if out.iter().any(|c| c.image_url == u) || out.len() >= MAX_CANDIDATES {
            return;
        }
        out.push(Candidate {
            image_url: u,
            found_in,
            width,
            alt,
        });
    };

    for (selector, found_in) in [
        (r#"meta[property="og:image:secure_url"]"#, "og:image"),
        (r#"meta[property="og:image"]"#, "og:image"),
        (r#"meta[name="twitter:image"]"#, "twitter:image"),
    ] {
        for el in doc.select(&sel(selector)) {
            if let Some(c) = el.value().attr("content") {
                push(c, found_in, None, None);
            }
        }
    }
    let mut title = None;
    for el in doc.select(&sel(r#"script[type="application/ld+json"]"#)) {
        let text: String = el.text().collect();
        let Ok(json) = serde_json::from_str::<Json>(text.trim()) else {
            continue;
        };
        let mut products = Vec::new();
        find_products(&json, &mut products);
        for p in products {
            if title.is_none() {
                title = p["name"].as_str().map(str::to_string);
            }
            for img in images_of(&p["image"]) {
                push(&img, "json-ld", None, None);
            }
        }
    }
    for el in doc.select(&sel(r#"link[rel="image_src"]"#)) {
        if let Some(h) = el.value().attr("href") {
            push(h, "image_src", None, None);
        }
    }
    for el in doc.select(&sel("img")) {
        let v = el.value();
        let alt = v
            .attr("alt")
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string);
        // The largest srcset candidate, or the src with its width attribute.
        let from_srcset = v
            .attr("srcset")
            .or_else(|| v.attr("data-srcset"))
            .and_then(largest_in_srcset);
        let (src, width) = match from_srcset {
            Some((u, w)) => (Some(u), Some(w)),
            None => (
                v.attr("src").or_else(|| v.attr("data-src")).map(str::to_string),
                v.attr("width").and_then(|w| w.trim().parse::<u32>().ok()),
            ),
        };
        let (Some(src), Some(width)) = (src, width) else {
            continue;
        };
        let height = v.attr("height").and_then(|h| h.trim().parse::<u32>().ok());
        if width.min(height.unwrap_or(width)) > MIN_IMAGE_SIDE {
            push(&src, "img", Some(width), alt);
        }
    }
    if title.is_none() {
        title = doc
            .select(&sel(r#"meta[property="og:title"]"#))
            .next()
            .and_then(|e| e.value().attr("content").map(str::to_string))
            .or_else(|| doc.select(&sel("title")).next().map(|t| t.text().collect::<String>()))
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
    }
    ProductPage {
        shop_link: shop_link.to_string(),
        title,
        images: out,
        blocked: None,
    }
}

fn absolute(base: &Url, raw: &str) -> Option<String> {
    let u = base.join(raw.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") || u.path().to_ascii_lowercase().ends_with(".svg") {
        return None;
    }
    Some(u.to_string())
}

fn largest_in_srcset(srcset: &str) -> Option<(String, u32)> {
    srcset
        .split(',')
        .filter_map(|c| {
            let mut parts = c.split_whitespace();
            let url = parts.next()?;
            let w = parts.next()?.strip_suffix('w')?.parse::<u32>().ok()?;
            Some((url.to_string(), w))
        })
        .max_by_key(|(_, w)| *w)
}

fn find_products(v: &Json, out: &mut Vec<Json>) {
    match v {
        Json::Array(items) => items.iter().for_each(|i| find_products(i, out)),
        Json::Object(o) => {
            let is_product = match o.get("@type") {
                Some(Json::String(t)) => t == "Product" || t == "ProductGroup",
                Some(Json::Array(ts)) => ts.iter().any(|t| t == "Product" || t == "ProductGroup"),
                _ => false,
            };
            if is_product {
                out.push(v.clone());
            }
            if let Some(g) = o.get("@graph") {
                find_products(g, out);
            }
            if let Some(vs) = o.get("hasVariant") {
                find_products(vs, out);
            }
        }
        _ => {}
    }
}

fn images_of(v: &Json) -> Vec<String> {
    match v {
        Json::String(s) => vec![s.clone()],
        Json::Array(items) => items.iter().flat_map(images_of).collect(),
        Json::Object(o) => o
            .get("url")
            .or_else(|| o.get("contentUrl"))
            .and_then(Json::as_str)
            .map(|s| vec![s.to_string()])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_candidates_in_order() {
        let html = r#"<html><head>
            <title> Tee | Shop </title>
            <meta property="og:image" content="/img/main.jpg">
            <script type="application/ld+json">{"@context":"https://schema.org","@graph":[
              {"@type":"Product","name":"Crew Tee","image":["https://cdn.example/a.jpg",{"url":"https://cdn.example/b.jpg"}]}]}</script>
            </head><body>
            <img src="/img/main.jpg" width="600">
            <img src="/icon.png" width="32" height="32">
            <img srcset="/s/400.jpg 400w, /s/1200.jpg 1200w" alt=" Back view ">
            <img src="/logo.svg" width="500">
            </body></html>"#;
        let page = parse(
            html,
            &Url::parse("https://shop.example/p/1?c=white").unwrap(),
            "https://shop.example/p/1?c=white",
        );
        let urls: Vec<&str> = page.images.iter().map(|c| c.image_url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://shop.example/img/main.jpg",
                "https://cdn.example/a.jpg",
                "https://cdn.example/b.jpg",
                "https://shop.example/s/1200.jpg",
            ]
        );
        assert_eq!(page.title.as_deref(), Some("Crew Tee"));
        assert_eq!(page.images[3].alt.as_deref(), Some("Back view"));
        assert_eq!(page.shop_link, "https://shop.example/p/1?c=white");
    }

    #[test]
    fn bot_checks() {
        assert!(looks_like_a_bot_check(
            "<html><body>Please complete the CAPTCHA</body></html>"
        ));
        assert!(!looks_like_a_bot_check("<html><body>Crew Tee $24.90</body></html>"));
    }
}
