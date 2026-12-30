//! The Whering session: the extension's sign-in handoff once, then Firebase ID tokens on demand.
//!
//! Sign-in (once, [`link`]): the web app hands the extension a one-time `authCode`. The extension
//! exchanges it at `auth/exchange-auth-code` for a Firebase custom token and signs in with
//! `accounts:signInWithCustomToken`. Only the resulting refresh token is kept.
//!
//! Afterwards ([`Session`]): ID tokens (an hour each) come from `securetoken`, as the Firebase SDK
//! gets them. The uid is the token's `user_id` claim: the custom-token sign-in returns no
//! `localId`, and a missing uid would be sent as `null`, which Whering answers as a stranger.

use std::time::{Duration, Instant};

use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value as Json};
use tokio::sync::Mutex;
use url::Url;

use crate::extension;

/// Where the session talks. [`Endpoints::default`] is the real thing; tests point elsewhere.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub api: Url,
    pub identity_toolkit: Url,
    pub secure_token: Url,
    pub api_key: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            api: Url::parse(extension::API_BASE).expect("static URL"),
            identity_toolkit: Url::parse(extension::IDENTITY_TOOLKIT).expect("static URL"),
            secure_token: Url::parse(extension::SECURE_TOKEN).expect("static URL"),
            api_key: extension::FIREBASE_API_KEY.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    /// The link is gone (signed out everywhere, password changed, account disabled).
    #[error("the Whering link no longer works ({0}); link again with `wardrobe-mcp link`")]
    Revoked(String),
    #[error("cannot reach Firebase right now: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Unexpected(String),
}

/// The claims this server reads from a Firebase ID token. The token is not verified here: it comes
/// straight from Google over TLS, and Whering verifies it.
#[derive(Debug, Deserialize)]
struct Claims {
    user_id: Option<String>,
    sub: Option<String>,
}

fn claims(id_token: &str) -> Result<Claims, LinkError> {
    let payload = id_token
        .split('.')
        .nth(1)
        .ok_or_else(|| LinkError::Unexpected("the ID token is not a JWT".into()))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|_| LinkError::Unexpected("the ID token's payload is not base64url".into()))?;
    serde_json::from_slice(&bytes).map_err(|_| LinkError::Unexpected("the ID token's payload is not JSON".into()))
}

/// The uid in an ID token (`user_id`, which Firebase sets equal to `sub`).
pub fn uid_of(id_token: &str) -> Result<String, LinkError> {
    let c = claims(id_token)?;
    let uid = c
        .user_id
        .or(c.sub)
        .filter(|u| !u.is_empty() && u != "null")
        .ok_or_else(|| LinkError::Unexpected("the ID token names no user".into()))?;
    if !uid.chars().all(|ch| ch.is_ascii_alphanumeric()) || uid.len() > 128 {
        return Err(LinkError::Unexpected(
            "the ID token's user id has unexpected characters".into(),
        ));
    }
    Ok(uid)
}

fn firebase_error(body: &Json) -> String {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .unwrap_or("unknown error")
        .to_string()
}

#[derive(Clone)]
struct Cached {
    id_token: String,
    uid: String,
    refresh_at: Instant,
}

/// A live session, from a refresh token.
pub struct Session {
    http: reqwest::Client,
    ep: Endpoints,
    refresh_token: Mutex<String>,
    cached: Mutex<Option<Cached>>,
}

/// An ID token and its uid.
#[derive(Debug, Clone)]
pub struct Token {
    pub id_token: String,
    pub uid: String,
}

impl Session {
    pub fn new(ep: Endpoints, refresh_token: String) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("static HTTP client settings");
        Session {
            http,
            ep,
            refresh_token: Mutex::new(refresh_token),
            cached: Mutex::new(None),
        }
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.ep
    }

    /// A current ID token, refreshed five minutes before it expires.
    pub async fn token(&self) -> Result<Token, LinkError> {
        let mut cached = self.cached.lock().await;
        if let Some(c) = cached.as_ref().filter(|c| Instant::now() < c.refresh_at) {
            return Ok(Token {
                id_token: c.id_token.clone(),
                uid: c.uid.clone(),
            });
        }
        let fresh = self.refresh().await?;
        let token = Token {
            id_token: fresh.id_token.clone(),
            uid: fresh.uid.clone(),
        };
        *cached = Some(fresh);
        Ok(token)
    }

    /// Drop the cached ID token (after Whering refused it).
    pub async fn invalidate(&self) {
        *self.cached.lock().await = None;
    }

    async fn refresh(&self) -> Result<Cached, LinkError> {
        let current = self.refresh_token.lock().await.clone();
        let mut url = self
            .ep
            .secure_token
            .join("token")
            .map_err(|e| LinkError::Unexpected(e.to_string()))?;
        url.query_pairs_mut().append_pair("key", &self.ep.api_key);
        let resp = self
            .http
            .post(url)
            .form(&[("grant_type", "refresh_token"), ("refresh_token", current.as_str())])
            .send()
            .await
            .map_err(|e| LinkError::Unavailable(e.without_url().to_string()))?;
        let status = resp.status();
        let body: Json = resp.json().await.unwrap_or(Json::Null);
        if status.as_u16() == 400 || status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(LinkError::Revoked(firebase_error(&body)));
        }
        if !status.is_success() {
            return Err(LinkError::Unavailable(format!(
                "HTTP {status}: {}",
                firebase_error(&body)
            )));
        }
        let id_token = body["id_token"]
            .as_str()
            .ok_or_else(|| LinkError::Unexpected("the token refresh returned no id_token".into()))?
            .to_string();
        let uid = uid_of(&id_token)?;
        if let Some(said) = body["user_id"].as_str() {
            if said != uid {
                return Err(LinkError::Unexpected(
                    "the refresh and its ID token name different users".into(),
                ));
            }
        }
        let lifetime = body["expires_in"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| body["expires_in"].as_u64())
            .unwrap_or(3600);
        if let Some(next) = body["refresh_token"].as_str() {
            if next != current {
                tracing::warn!("Firebase issued a new refresh token, kept in memory only; the sealed one may stop working: run `wardrobe-mcp link` again and reseal it");
                *self.refresh_token.lock().await = next.to_string();
            }
        }
        Ok(Cached {
            id_token,
            uid,
            refresh_at: Instant::now() + Duration::from_secs(lifetime.saturating_sub(300).max(60)),
        })
    }
}

/// Pull the one-time code out of the `chrome-extension://…/index.html?authCode=…` URL the web app
/// redirects to, or take a bare code.
pub fn parse_auth_code(input: &str) -> Result<String, String> {
    let input = input.trim();
    let code = match input.find("authCode=") {
        Some(i) => input[i + "authCode=".len()..]
            .split(['&', '#', '"', '\'', ' '])
            .next()
            .unwrap_or(""),
        None => input,
    };
    if code.len() < 8 || code.len() > 512 || !code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("no authCode found: paste the chrome-extension://…?authCode=… URL, or the code itself".into());
    }
    Ok(code.to_string())
}

/// The result of linking: what to keep, and who it is.
#[derive(Debug, Clone)]
pub struct Linked {
    pub uid: String,
    pub refresh_token: String,
    pub first_name: Option<String>,
}

/// The extension's sign-in handoff: exchange the code, sign in with the custom token, and read the
/// profile the popup greets you with.
pub async fn link(ep: &Endpoints, code: &str) -> Result<Linked, LinkError> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("static HTTP client settings");
    let unavailable = |e: reqwest::Error| LinkError::Unavailable(e.without_url().to_string());

    // 1. auth/exchange-auth-code, as `exchangeAuthCodeForFirebaseToken` sends it.
    let url = ep
        .api
        .join("auth/exchange-auth-code")
        .map_err(|e| LinkError::Unexpected(e.to_string()))?;
    let resp = http
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(json!({ "auth_code": code }).to_string())
        .send()
        .await
        .map_err(unavailable)?;
    let status = resp.status();
    let body: Json = resp.json().await.unwrap_or(Json::Null);
    if !status.is_success() {
        let why = body["error"]
            .as_str()
            .unwrap_or(status.canonical_reason().unwrap_or("error"));
        return Err(LinkError::Revoked(format!("the code was refused: {why}")));
    }
    let custom = body["id_token"]
        .as_str()
        .ok_or_else(|| LinkError::Unexpected("Unexpected response from auth code exchange endpoint".into()))?;

    // 2. Firebase sign-in with the custom token. (The `./` keeps `accounts:` from reading as a URL scheme.)
    let mut url = ep
        .identity_toolkit
        .join("./accounts:signInWithCustomToken")
        .map_err(|e| LinkError::Unexpected(e.to_string()))?;
    url.query_pairs_mut().append_pair("key", &ep.api_key);
    let resp = http
        .post(url)
        .json(&json!({ "token": custom, "returnSecureToken": true }))
        .send()
        .await
        .map_err(unavailable)?;
    let status = resp.status();
    let body: Json = resp.json().await.unwrap_or(Json::Null);
    if !status.is_success() {
        return Err(LinkError::Revoked(format!(
            "Firebase refused the sign-in: {}",
            firebase_error(&body)
        )));
    }
    let id_token = body["idToken"]
        .as_str()
        .ok_or_else(|| LinkError::Unexpected("the sign-in returned no idToken".into()))?;
    let refresh_token = body["refreshToken"]
        .as_str()
        .ok_or_else(|| LinkError::Unexpected("the sign-in returned no refreshToken".into()))?
        .to_string();
    let uid = uid_of(id_token)?;

    // 3. users/{uid}, the popup's greeting: proves the uid is the account's.
    let url = ep
        .api
        .join(&format!("users/{uid}"))
        .map_err(|e| LinkError::Unexpected(e.to_string()))?;
    let resp = http.get(url).bearer_auth(id_token).send().await.map_err(unavailable)?;
    if !resp.status().is_success() {
        return Err(LinkError::Unexpected(format!(
            "signed in, but users/{{uid}} answered HTTP {}",
            resp.status().as_u16()
        )));
    }
    let profile: Json = resp.json().await.unwrap_or(Json::Null);
    Ok(Linked {
        uid,
        refresh_token,
        first_name: profile["first_name"].as_str().map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(payload: Json) -> String {
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            b.encode(b"{\"alg\":\"RS256\"}"),
            b.encode(payload.to_string())
        )
    }

    #[test]
    fn uid_comes_from_the_token() {
        assert_eq!(
            uid_of(&jwt(json!({"user_id": "abc123", "sub": "abc123"}))).unwrap(),
            "abc123"
        );
        assert_eq!(uid_of(&jwt(json!({"sub": "xyz"}))).unwrap(), "xyz");
        assert!(uid_of(&jwt(json!({"user_id": "null"}))).is_err());
        assert!(uid_of(&jwt(json!({"user_id": "../x"}))).is_err());
        assert!(uid_of("nope").is_err());
    }

    #[test]
    fn auth_codes() {
        let code = "ad7a48f3ab370d990db4324afbc268fee777e621";
        assert_eq!(
            parse_auth_code(&format!("chrome-extension://kjdg/index.html?authCode={code}")).unwrap(),
            code
        );
        assert_eq!(
            parse_auth_code(&format!(
                "Prevented navigation to \"chrome-extension://kjdg/index.html?authCode={code}\" due to an unknown protocol."
            ))
            .unwrap(),
            code
        );
        assert_eq!(parse_auth_code(&format!("  {code}\n")).unwrap(), code);
        assert!(parse_auth_code("https://example.com/").is_err());
        assert!(parse_auth_code("authCode=x;rm").is_err());
    }
}
