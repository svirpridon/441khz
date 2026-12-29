//! Signed links for things that can't sign in: Sonos speakers fetching a stream or a
//! cover. A link carries `?exp=<unix seconds>&sig=<HMAC>` over its path; the key is a file
//! in the data directory, so links survive restarts and nobody else can make them.

use super::Shared;
use super::auth::User;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::response::Response;
use sha1::{Digest, Sha1};

/// The signing key, made on first use.
pub fn load_key(data: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    let path = data.join("signing.key");
    match std::fs::read_to_string(&path) {
        Ok(k) if k.trim().len() >= 32 => Ok(k.trim().as_bytes().to_vec()),
        _ => {
            let k = super::random_token()?;
            std::fs::write(&path, &k)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            Ok(k.into_bytes())
        }
    }
}

/// HMAC-SHA1 (RFC 2104), hex.
fn hmac(key: &[u8], msg: &str) -> String {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..20].copy_from_slice(&Sha1::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |b: u8| k.iter().map(|x| x ^ b).collect::<Vec<u8>>();
    let inner = Sha1::new()
        .chain_update(pad(0x36))
        .chain_update(msg.as_bytes())
        .finalize();
    let outer = Sha1::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize();
    outer.iter().map(|b| format!("{b:02x}")).collect()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `path` (already percent-encoded, as it will appear in the URL) plus a signature good
/// for at least `ttl` seconds. Expiry is rounded up to `round` so the same thing gets the
/// same link for a while (Sonos caches cover art by URL).
pub fn sign(key: &[u8], path: &str, ttl: u64, round: u64) -> String {
    let exp = (now() + ttl).div_ceil(round) * round;
    let sig = hmac(key, &format!("{path}\n{exp}"));
    format!("{path}?exp={exp}&sig={sig}")
}

fn verify(key: &[u8], path: &str, query: &str) -> bool {
    let mut exp = None;
    let mut sig = None;
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("exp", v)) => exp = v.parse::<u64>().ok(),
            Some(("sig", v)) => sig = Some(v),
            _ => {}
        }
    }
    let (Some(exp), Some(sig)) = (exp, sig) else {
        return false;
    };
    let want = hmac(key, &format!("{path}\n{exp}"));
    // Constant-time compare: no early exit on the first differing byte.
    exp >= now()
        && want.len() == sig.len()
        && want
            .bytes()
            .zip(sig.bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            == 0
}

/// A signed-in user or a valid signed link.
pub struct Allowed;

impl FromRequestParts<Shared> for Allowed {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, app: &Shared) -> Result<Self, Response> {
        if let Some(q) = parts.uri.query()
            && verify(&app.sign_key, parts.uri.path(), q)
        {
            return Ok(Allowed);
        }
        User::from_request_parts(parts, app).await.map(|_| Allowed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_2202() {
        assert_eq!(
            hmac(b"Jefe", "what do ya want for nothing?"),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
    }

    #[test]
    fn links_verify_until_they_expire() {
        let url = sign(b"k", "/stream/cd/x/01", 60, 1);
        let (path, q) = url.split_once('?').unwrap();
        assert!(verify(b"k", path, q));
        assert!(!verify(b"other", path, q));
        assert!(!verify(b"k", "/stream/cd/x/02", q));
        let stale = format!("exp=1&sig={}", hmac(b"k", &format!("{path}\n1")));
        assert!(!verify(b"k", path, &stale));
    }
}
