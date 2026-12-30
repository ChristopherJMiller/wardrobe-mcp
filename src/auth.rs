//! Bearer-token check for the MCP endpoint.
//!
//! The token must be an ID token from `OIDC_ISSUER`:
//! - signed by a key from the issuer's JWKS (found through OIDC discovery;
//!   the set is re-fetched when a token names an unknown `kid`), with an
//!   asymmetric algorithm only;
//! - `iss` equal to the issuer, `exp` in the future (`nbf`, if present, past);
//! - its client, which is `aud` when `aud` holds one value and `azp`
//!   otherwise, equal to `EXPECTED_CLIENT_ID`, and `aud` naming that id;
//! - an `email` on the allowlist file (one per line, `#` comments,
//!   case-insensitive), with `email_verified` not false. The list fails
//!   closed: once it is unreadable or empty, everyone is refused.
//!
//! Any failure is a 401 with `WWW-Authenticate: Bearer`. There is no way to
//! turn this off.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use jsonwebtoken::jwk::{JwkSet, PublicKeyUse};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock};

const ALLOWED_ALGS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// How often an unknown `kid` may trigger a JWKS fetch.
const MIN_REFRESH: Duration = Duration::from_secs(10);
/// How long a fetched JWKS is trusted before it is fetched again on use.
const MAX_KEY_AGE: Duration = Duration::from_secs(3600);
const LEEWAY_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub client_id: String,
    pub email: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("no bearer token")]
    NoToken,
    #[error("invalid token: {0}")]
    Invalid(String),
    #[error("the token is for another client")]
    WrongClient,
    #[error("the token's email is not allowed")]
    NotAllowed,
    #[error("cannot verify tokens right now: {0}")]
    Unavailable(String),
}

/// The allowlist file, re-read when it changes.
pub struct AllowList {
    path: PathBuf,
    reload_every: Duration,
    state: std::sync::Mutex<(HashSet<String>, Option<SystemTime>, Instant)>,
}

fn parse_emails(text: &str) -> HashSet<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect()
}

impl AllowList {
    /// Load the list; an unreadable or empty list stops startup.
    pub fn load(path: PathBuf) -> anyhow::Result<Self> {
        let text =
            std::fs::read_to_string(&path).map_err(|e| anyhow::anyhow!("cannot read ALLOWED_EMAILS_FILE: {e}"))?;
        let emails = parse_emails(&text);
        if emails.is_empty() {
            anyhow::bail!("ALLOWED_EMAILS_FILE lists no addresses");
        }
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        Ok(AllowList {
            path,
            reload_every: Duration::from_secs(10),
            state: std::sync::Mutex::new((emails, mtime, Instant::now())),
        })
    }

    /// How often the file's modification time is checked (default 10 s).
    pub fn with_reload_every(mut self, d: Duration) -> Self {
        self.reload_every = d;
        self
    }

    pub fn permits(&self, email: &str) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.2.elapsed() >= self.reload_every {
            st.2 = Instant::now();
            let mtime = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
            if mtime != st.1 {
                st.1 = mtime;
                // Fails closed: an emptied list revokes, and an unreadable one
                // refuses everyone until it is readable again.
                match std::fs::read_to_string(&self.path) {
                    Ok(text) => {
                        st.0 = parse_emails(&text);
                        tracing::info!(entries = st.0.len(), "allowlist reloaded");
                    }
                    Err(e) => {
                        st.0.clear();
                        tracing::warn!(error = %e, "allowlist unreadable; refusing everyone");
                    }
                }
            }
        }
        st.0.contains(&email.trim().to_lowercase())
    }
}

struct Key {
    kid: Option<String>,
    alg: Option<Algorithm>,
    key: DecodingKey,
}

#[derive(Default)]
struct Keys {
    jwks_uri: Option<String>,
    keys: Vec<Key>,
    fetched: Option<Instant>,
}

pub struct Verifier {
    issuer: String,
    client_id: String,
    emails: AllowList,
    http: reqwest::Client,
    keys: RwLock<Keys>,
    last_fetch: Mutex<Option<Instant>>,
    min_refresh: Duration,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Aud {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
    #[serde(default)]
    aud: Option<Aud>,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<serde_json::Value>,
}

/// The token's client: `aud` if it holds one value, else `azp`.
pub fn client_of(aud: &[String], azp: Option<&str>) -> Option<String> {
    match aud.len() {
        0 => None,
        1 => Some(aud[0].clone()),
        _ => azp.filter(|a| !a.is_empty()).map(str::to_string),
    }
}

/// Whether a token is for `expected`: its client is `expected`, and `aud`
/// names it (so an `azp` alone cannot carry a token minted for other
/// audiences).
pub fn is_for_client(aud: &[String], azp: Option<&str>, expected: &str) -> bool {
    client_of(aud, azp).as_deref() == Some(expected) && aud.iter().any(|a| a == expected)
}

impl Verifier {
    pub fn new(issuer: &str, client_id: &str, emails: AllowList) -> anyhow::Result<Self> {
        if issuer.trim().is_empty() || client_id.trim().is_empty() {
            anyhow::bail!("OIDC_ISSUER and EXPECTED_CLIENT_ID must be set");
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Verifier {
            issuer: issuer.trim().trim_end_matches('/').to_string(),
            client_id: client_id.trim().to_string(),
            emails,
            http,
            keys: RwLock::new(Keys::default()),
            last_fetch: Mutex::new(None),
            min_refresh: MIN_REFRESH,
        })
    }

    /// How often an unknown `kid` may trigger a JWKS fetch (default 10 s).
    pub fn with_min_refresh(mut self, d: Duration) -> Self {
        self.min_refresh = d;
        self
    }

    /// Fetch discovery (once) and the JWKS. Rate-limited unless `force`.
    async fn fetch_keys(&self, force: bool) -> Result<(), AuthError> {
        let mut last = self.last_fetch.lock().await;
        if !force && last.is_some_and(|t| t.elapsed() < self.min_refresh) {
            return Ok(());
        }
        *last = Some(Instant::now());
        let jwks_uri = match self.keys.read().await.jwks_uri.clone() {
            Some(u) => u,
            None => {
                let url = format!("{}/.well-known/openid-configuration", self.issuer);
                let d: Discovery = self
                    .http
                    .get(&url)
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|e| AuthError::Unavailable(format!("discovery: {}", e.without_url())))?
                    .json()
                    .await
                    .map_err(|e| AuthError::Unavailable(format!("discovery: {}", e.without_url())))?;
                if d.issuer.trim_end_matches('/') != self.issuer {
                    return Err(AuthError::Unavailable("discovery names a different issuer".into()));
                }
                d.jwks_uri
            }
        };
        let set: JwkSet = self
            .http
            .get(&jwks_uri)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| AuthError::Unavailable(format!("jwks: {}", e.without_url())))?
            .json()
            .await
            .map_err(|e| AuthError::Unavailable(format!("jwks: {}", e.without_url())))?;
        let mut keys = Vec::new();
        for jwk in &set.keys {
            if matches!(jwk.common.public_key_use, Some(PublicKeyUse::Encryption)) {
                continue;
            }
            let alg = jwk
                .common
                .key_algorithm
                .and_then(|a| format!("{a:?}").parse::<Algorithm>().ok());
            if let Ok(key) = DecodingKey::from_jwk(jwk) {
                keys.push(Key {
                    kid: jwk.common.key_id.clone(),
                    alg,
                    key,
                });
            }
        }
        let mut st = self.keys.write().await;
        st.jwks_uri = Some(jwks_uri);
        st.keys = keys;
        st.fetched = Some(Instant::now());
        Ok(())
    }

    /// Verify an `Authorization` header value. The key set is re-fetched when
    /// it is stale, and (rate-limited) when the token names an unknown `kid`.
    pub async fn verify(&self, authorization: Option<&str>) -> Result<Identity, AuthError> {
        let token = authorization
            .and_then(|h| {
                let (scheme, tok) = h.trim().split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then(|| tok.trim())
            })
            .filter(|t| !t.is_empty())
            .ok_or(AuthError::NoToken)?;
        let header = decode_header(token).map_err(|e| AuthError::Invalid(e.to_string()))?;
        if !ALLOWED_ALGS.contains(&header.alg) {
            return Err(AuthError::Invalid("algorithm not allowed".into()));
        }
        let stale = self.keys.read().await.fetched.is_none_or(|t| t.elapsed() > MAX_KEY_AGE);
        if stale {
            self.fetch_keys(true).await?;
        }
        let data = match self.try_decode(token, &header).await {
            Some(r) => r?,
            None => {
                self.fetch_keys(false).await?;
                self.try_decode(token, &header)
                    .await
                    .ok_or_else(|| AuthError::Invalid("unknown signing key".into()))??
            }
        };
        let aud: Vec<String> = match data.aud {
            Some(Aud::One(a)) => vec![a],
            Some(Aud::Many(v)) => v,
            None => Vec::new(),
        };
        if !is_for_client(&aud, data.azp.as_deref(), &self.client_id) {
            return Err(AuthError::WrongClient);
        }
        let client = self.client_id.clone();
        let email = data
            .email
            .filter(|e| !e.trim().is_empty())
            .ok_or(AuthError::NotAllowed)?;
        let unverified = match &data.email_verified {
            Some(serde_json::Value::Bool(false)) => true,
            Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("false"),
            _ => false,
        };
        if unverified || !self.emails.permits(&email) {
            return Err(AuthError::NotAllowed);
        }
        Ok(Identity {
            client_id: client,
            email,
        })
    }

    /// `None` if no key matches the token's `kid`.
    async fn try_decode(&self, token: &str, header: &jsonwebtoken::Header) -> Option<Result<Claims, AuthError>> {
        let st = self.keys.read().await;
        let candidates: Vec<&Key> = match &header.kid {
            Some(kid) => st
                .keys
                .iter()
                .filter(|k| k.kid.as_deref() == Some(kid.as_str()))
                .collect(),
            None if st.keys.len() == 1 => st.keys.iter().collect(),
            None => Vec::new(),
        };
        let key = candidates.first()?;
        if key.alg.is_some_and(|a| a != header.alg) {
            return Some(Err(AuthError::Invalid("algorithm does not match the key".into())));
        }
        let mut v = Validation::new(header.alg);
        v.algorithms = vec![header.alg];
        v.set_issuer(&[&self.issuer]);
        v.validate_aud = false;
        v.validate_nbf = true;
        v.leeway = LEEWAY_SECS;
        v.set_required_spec_claims(&["exp", "iss"]);
        Some(
            decode::<Claims>(token, &key.key, &v)
                .map(|d| d.claims)
                .map_err(|e| AuthError::Invalid(e.to_string())),
        )
    }
}

/// The 401 every failure gets.
pub fn unauthorized(err: &AuthError) -> Response {
    let challenge = match err {
        AuthError::NoToken => "Bearer",
        _ => "Bearer error=\"invalid_token\"",
    };
    let mut resp = (StatusCode::UNAUTHORIZED, "unauthorized\n").into_response();
    resp.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static(challenge));
    resp
}

/// axum middleware for the MCP route.
pub async fn require_token(State(v): State<Arc<Verifier>>, mut req: Request, next: Next) -> Response {
    let header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string);
    match v.verify(header.as_deref()).await {
        Ok(id) => {
            tracing::debug!(client = %id.client_id, "token accepted");
            req.extensions_mut().insert(id);
            next.run(req).await
        }
        Err(e) => {
            match &e {
                AuthError::Unavailable(why) => tracing::warn!(reason = %why, "token check unavailable"),
                other => tracing::info!(reason = %other, "token refused"),
            }
            unauthorized(&e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_rule() {
        let one = vec!["a".to_string()];
        let many = vec!["a".to_string(), "b".to_string()];
        assert_eq!(client_of(&one, Some("z")).as_deref(), Some("a"));
        assert_eq!(client_of(&many, Some("b")).as_deref(), Some("b"));
        assert_eq!(client_of(&many, None), None);
        assert_eq!(client_of(&many, Some("")), None);
        assert_eq!(client_of(&[], Some("a")), None);
    }

    #[test]
    fn audience_must_name_the_client() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(is_for_client(&s(&["me"]), None, "me"));
        assert!(is_for_client(&s(&["other", "me"]), Some("me"), "me"));
        // azp names us, but the token was minted only for other audiences.
        assert!(!is_for_client(&s(&["x", "y"]), Some("me"), "me"));
        // aud names us, but the token's client is someone else.
        assert!(!is_for_client(&s(&["me", "other"]), Some("other"), "me"));
        assert!(!is_for_client(&s(&["other"]), Some("me"), "me"));
        assert!(!is_for_client(&[], Some("me"), "me"));
    }

    fn bump_mtime(path: &std::path::Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn allowlist_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("emails");
        std::fs::write(&path, "Me@Example.com\n").unwrap();
        let list = AllowList::load(path.clone()).unwrap().with_reload_every(Duration::ZERO);
        assert!(list.permits("me@example.com"));

        // Emptied: revoked.
        std::fs::write(&path, "# nobody\n").unwrap();
        bump_mtime(&path, 5);
        assert!(!list.permits("me@example.com"));

        // Refilled: allowed again.
        std::fs::write(&path, "me@example.com\n").unwrap();
        bump_mtime(&path, 10);
        assert!(list.permits("me@example.com"));

        // Gone: everyone refused.
        std::fs::remove_file(&path).unwrap();
        assert!(!list.permits("me@example.com"));
    }

    #[test]
    fn email_list_parsing() {
        let set = parse_emails("# admins\nA@Example.com\n\n  b@example.com  # second\n#c@example.com\n");
        assert!(set.contains("a@example.com"));
        assert!(set.contains("b@example.com"));
        assert_eq!(set.len(), 2);
    }
}
