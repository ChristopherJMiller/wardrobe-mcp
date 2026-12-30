//! Configuration from the environment.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::saver::Limits;

const MIB: u64 = 1024 * 1024;

/// The largest MCP request body accepted by default: room for a few base64 images.
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 24 * MIB as usize;

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: SocketAddr,
    pub oidc_issuer: String,
    pub expected_client_id: String,
    pub allowed_emails_file: PathBuf,
    /// Accepted `Host` headers; empty means any (every request needs a token).
    pub allowed_hosts: Vec<String>,
    /// A file holding the Firebase refresh token `wardrobe-mcp link` produced.
    pub refresh_token_file: PathBuf,
    /// Where the ledger lives.
    pub data_dir: PathBuf,
    pub limits: Limits,
    /// The largest MCP request body, in bytes (rmcp's own default is 4 MiB).
    pub max_request_bytes: usize,
}

fn list(v: Option<String>) -> Vec<String> {
    v.unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

impl Config {
    /// Read the configuration through `get` (the environment, or a map in tests). Every problem is
    /// reported at once.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config, Vec<String>> {
        let mut errs = Vec::new();
        let get = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        let mut required = |k: &str| match get(k) {
            Some(v) => v.trim().to_string(),
            None => {
                errs.push(format!("{k} is required"));
                String::new()
            }
        };
        let oidc_issuer = required("OIDC_ISSUER");
        let expected_client_id = required("EXPECTED_CLIENT_ID");
        let allowed_emails_file = PathBuf::from(required("ALLOWED_EMAILS_FILE"));
        let refresh_token_file = PathBuf::from(required("WHERING_REFRESH_TOKEN_FILE"));

        if get("AUTH_DISABLED_FOR_LOCAL_DEV").is_some() {
            errs.push("AUTH_DISABLED_FOR_LOCAL_DEV does not exist: there is no way to turn the token check off; use a test issuer".into());
        }
        if !oidc_issuer.is_empty() && !oidc_issuer.starts_with("https://") && !oidc_issuer.starts_with("http://") {
            errs.push("OIDC_ISSUER must be an http(s) URL".into());
        }

        let bind_raw = get("BIND_ADDR").unwrap_or_else(|| "0.0.0.0:8080".into());
        let bind_norm = if bind_raw.starts_with(':') {
            format!("0.0.0.0{bind_raw}")
        } else {
            bind_raw.clone()
        };
        let bind = bind_norm.parse::<SocketAddr>().unwrap_or_else(|_| {
            errs.push("BIND_ADDR must be host:port, for example 0.0.0.0:8080".into());
            SocketAddr::from(([0, 0, 0, 0], 8080))
        });

        let mut number = |k: &str, default: u64, min: u64, max: u64| -> u64 {
            match get(k).map(|s| s.trim().parse::<u64>()) {
                None => default,
                Some(Ok(n)) if (min..=max).contains(&n) => n,
                Some(_) => {
                    errs.push(format!("{k} must be a whole number from {min} to {max}"));
                    default
                }
            }
        };
        let d = Limits::default();
        let limits = Limits {
            min_gap: Duration::from_secs(number("SAVE_MIN_GAP_SECS", d.min_gap.as_secs(), 2, 600)),
            per_hour: number("SAVES_PER_HOUR", d.per_hour as u64, 1, 1000) as usize,
            per_day: number("SAVES_PER_DAY", d.per_day as u64, 1, 5000) as usize,
            per_call: d.per_call,
            call_budget: Duration::from_secs(number("CALL_BUDGET_SECS", d.call_budget.as_secs(), 15, 600)),
        };
        let max_request_bytes = number("MAX_REQUEST_BYTES", DEFAULT_MAX_REQUEST_BYTES as u64, MIB, 64 * MIB) as usize;

        if errs.is_empty() {
            Ok(Config {
                bind,
                oidc_issuer,
                expected_client_id,
                allowed_emails_file,
                allowed_hosts: list(get("ALLOWED_HOSTS")),
                refresh_token_file,
                data_dir: PathBuf::from(get("DATA_DIR").unwrap_or_else(|| "/data".into())),
                limits,
                max_request_bytes,
            })
        } else {
            Err(errs)
        }
    }

    pub fn from_env() -> Result<Config, Vec<String>> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn read_refresh_token(&self) -> anyhow::Result<String> {
        let raw = std::fs::read_to_string(&self.refresh_token_file)
            .map_err(|e| anyhow::anyhow!("cannot read WHERING_REFRESH_TOKEN_FILE: {e}"))?;
        let t = raw.trim().to_string();
        if t.is_empty() {
            anyhow::bail!("WHERING_REFRESH_TOKEN_FILE is empty: run `wardrobe-mcp link`");
        }
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("OIDC_ISSUER", "https://issuer.example.com"),
            ("EXPECTED_CLIENT_ID", "client"),
            ("ALLOWED_EMAILS_FILE", "/run/emails"),
            ("WHERING_REFRESH_TOKEN_FILE", "/run/whering/refresh-token"),
        ])
    }

    fn load(m: &HashMap<&str, &str>) -> Result<Config, Vec<String>> {
        Config::from_lookup(|k| m.get(k).map(|v| v.to_string()))
    }

    #[test]
    fn defaults() {
        let c = load(&base()).unwrap();
        assert_eq!(c.bind.port(), 8080);
        assert_eq!(c.data_dir, PathBuf::from("/data"));
        assert_eq!(c.limits.min_gap, Duration::from_secs(5));
        assert_eq!((c.limits.per_hour, c.limits.per_day, c.limits.per_call), (60, 150, 10));
        assert_eq!(c.max_request_bytes, 24 * 1024 * 1024);
    }

    #[test]
    fn request_size_is_bytes_from_1_to_64_mib() {
        for (v, ok) in [
            ("1048576", Some(1048576)),
            ("67108864", Some(67108864)),
            ("25165824", Some(25165824)),
            ("1048575", None),
            ("67108865", None),
            ("24MiB", None),
        ] {
            let mut m = base();
            m.insert("MAX_REQUEST_BYTES", v);
            match (load(&m), ok) {
                (Ok(c), Some(n)) => assert_eq!(c.max_request_bytes, n, "{v}"),
                (Err(e), None) => assert!(e[0].contains("MAX_REQUEST_BYTES"), "{e:?}"),
                (r, _) => panic!("{v}: {:?}", r.map(|c| c.max_request_bytes)),
            }
        }
    }

    #[test]
    fn required_settings() {
        for k in [
            "OIDC_ISSUER",
            "EXPECTED_CLIENT_ID",
            "ALLOWED_EMAILS_FILE",
            "WHERING_REFRESH_TOKEN_FILE",
        ] {
            let mut m = base();
            m.remove(k);
            assert!(load(&m).unwrap_err().iter().any(|e| e.contains(k)), "{k}");
        }
    }

    #[test]
    fn there_is_no_bypass() {
        let mut m = base();
        m.insert("AUTH_DISABLED_FOR_LOCAL_DEV", "true");
        assert!(load(&m).unwrap_err()[0].contains("no way to turn the token check off"));
    }

    #[test]
    fn rejects_bad_values() {
        let mut m = base();
        m.insert("SAVE_MIN_GAP_SECS", "0");
        m.insert("SAVES_PER_DAY", "lots");
        m.insert("BIND_ADDR", "nope");
        assert_eq!(load(&m).unwrap_err().len(), 3);
        let mut m = base();
        m.insert("SAVE_MIN_GAP_SECS", "8");
        m.insert("BIND_ADDR", ":9000");
        let c = load(&m).unwrap();
        assert_eq!(c.limits.min_gap, Duration::from_secs(8));
        assert_eq!(c.bind.port(), 9000);
    }
}
