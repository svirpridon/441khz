//! Signing in through an OpenID Connect provider (Authelia, or any other), set up in the
//! settings file's `[oidc]` table. The authorization code flow with PKCE: `/auth/oidc`
//! sends the browser to the provider with a one-time `state` (kept here with the PKCE
//! verifier, a nonce and where to go after), and the provider sends it back to
//! `/auth/callback` with a code, which this server exchanges directly with the provider.
//! The ID token arrives over that TLS connection from the token endpoint, which OpenID
//! Connect Core §3.1.3.7 accepts in place of checking its signature; its issuer,
//! audience, expiry and nonce are still checked. The name and groups come from the
//! provider's userinfo endpoint (where Authelia puts them).
//!
//! A person is linked to a 441khz user by the provider's subject; the first time, by
//! name (`username_claim`), creating the user if `create_users` allows. `admin_group`,
//! when set, decides who is an admin at every sign-in.

use super::auth::{safe_next, start_session};
use super::{AppError, Shared, random_token};
use crate::config::Oidc;
use anyhow::{Context, Result, anyhow, bail};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A sign-in must come back within this long.
const PENDING_MINUTES: i64 = 10;
/// The provider's configuration is read again after this long.
const DISCOVERY_TTL: Duration = Duration::from_secs(3600);

static DISCOVERY: Mutex<Option<(String, Instant, Discovery)>> = Mutex::new(None);

#[derive(Clone, Debug, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: Option<String>,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .user_agent(format!("441khz/{}", crate::version::VERSION))
        .build()
        .into()
}

fn get_json(agent: &ureq::Agent, url: &str, bearer: Option<&str>) -> Result<Value> {
    let mut req = agent.get(url);
    if let Some(t) = bearer {
        req = req.header("authorization", &format!("Bearer {t}"));
    }
    let mut resp = req.call().with_context(|| format!("asking {url}"))?;
    let status = resp.status();
    let text = resp.body_mut().read_to_string()?;
    if status != 200 {
        bail!(
            "{url} answered HTTP {status}: {}",
            text.chars().take(200).collect::<String>()
        );
    }
    serde_json::from_str(&text).with_context(|| format!("{url} didn't answer JSON"))
}

fn discovery(o: &Oidc) -> Result<Discovery> {
    let issuer = o.issuer.trim_end_matches('/').to_string();
    {
        let d = DISCOVERY.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((i, at, d)) = d.as_ref()
            && *i == issuer
            && at.elapsed() < DISCOVERY_TTL
        {
            return Ok(d.clone());
        }
    }
    let v = get_json(
        &agent(),
        &format!("{issuer}/.well-known/openid-configuration"),
        None,
    )?;
    let d: Discovery = serde_json::from_value(v).context("the provider's configuration")?;
    if d.issuer.trim_end_matches('/') != issuer {
        bail!(
            "the provider calls itself {}, not {issuer} (the issuer in the settings)",
            d.issuer
        );
    }
    *DISCOVERY.lock().unwrap_or_else(|p| p.into_inner()) =
        Some((issuer, Instant::now(), d.clone()));
    Ok(d)
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// application/x-www-form-urlencoded, and query strings.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Where the provider sends the browser back: this server's address as the browser used it.
/// It has to be one of the client's redirect URIs at the provider, so a forged Host header
/// gets nowhere.
fn callback_url(headers: &HeaderMap) -> Result<String> {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
    let host = get("x-forwarded-host")
        .or_else(|| get("host"))
        .context("no Host header")?;
    let ok = |c: char| c.is_ascii_alphanumeric() || ".-:[]".contains(c);
    if host.is_empty() || !host.chars().all(ok) {
        bail!("odd Host header");
    }
    let proto = if get("x-forwarded-proto") == Some("https") {
        "https"
    } else {
        "http"
    };
    Ok(format!(
        "{proto}://{host}{}/auth/callback",
        super::forwarded_prefix(headers)
    ))
}

#[derive(Deserialize)]
pub struct StartQuery {
    next: Option<String>,
}

/// Off to the provider.
pub async fn start(
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<StartQuery>,
) -> Result<Response, AppError> {
    let Some(o) = app.cfg.oidc.clone() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let next = safe_next(q.next.as_deref()).to_string();
    let app2 = app.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<String> {
        let app = app2;
        let d = discovery(&o)?;
        let redirect = callback_url(&headers)?;
        let (state, nonce, verifier) = (random_token()?, random_token()?, random_token()?);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let conn = app.db()?;
        conn.execute(
            &format!(
                "DELETE FROM oidc_pending WHERE created_at < datetime('now', '-{PENDING_MINUTES} minutes')"
            ),
            [],
        )?;
        conn.execute(
            "INSERT INTO oidc_pending (state, nonce, verifier, redirect_uri, next) VALUES (?, ?, ?, ?, ?)",
            params![state, nonce, verifier, redirect, next],
        )?;
        let sep = if d.authorization_endpoint.contains('?') { '&' } else { '?' };
        Ok(format!(
            "{}{sep}{}",
            d.authorization_endpoint,
            form(&[
                ("response_type", "code"),
                ("client_id", &o.client_id),
                ("redirect_uri", &redirect),
                ("scope", "openid profile email groups"),
                ("state", &state),
                ("nonce", &nonce),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
            ])
        ))
    })
    .await?;
    Ok(match result {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => problem(&app, &format!("Couldn't reach the sign-in provider: {e:#}"))?,
    })
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Back from the provider.
pub async fn callback(
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Result<Response, AppError> {
    let Some(o) = app.cfg.oidc.clone() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if let Some(e) = q.error {
        let why = q.error_description.unwrap_or(e);
        return problem(&app, &format!("The sign-in provider said: {why}"));
    }
    let (Some(code), Some(state)) = (q.code, q.state) else {
        return problem(&app, "The sign-in provider sent nothing back.");
    };
    let app2 = app.clone();
    let result = tokio::task::spawn_blocking(move || finish(&app2, &o, &code, &state)).await?;
    match result {
        Ok((user_id, next)) => Ok(start_session(&app.db()?, user_id, &headers, &next)?),
        Err(e) => problem(&app, &format!("{e:#}")),
    }
}

/// The login page with a message instead of a sign-in.
fn problem(app: &Shared, msg: &str) -> Result<Response, AppError> {
    super::auth::login_with_problem(app, msg)
}

/// Exchange the code, check what comes back, and find (or make) the user.
fn finish(app: &Shared, o: &Oidc, code: &str, state: &str) -> Result<(i64, String)> {
    let conn = app.db()?;
    let pending: Option<(String, String, String, String)> = conn
        .query_row(
            &format!(
                "DELETE FROM oidc_pending WHERE state = ?
                   AND created_at >= datetime('now', '-{PENDING_MINUTES} minutes')
                 RETURNING nonce, verifier, redirect_uri, next"
            ),
            [state],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((nonce, verifier, redirect, next)) = pending else {
        bail!("That sign-in expired or was already used; try again.");
    };
    let d = discovery(o)?;
    let secret = o.secret()?;
    let agent = agent();
    let mut fields = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect.as_str()),
        ("code_verifier", verifier.as_str()),
    ];
    let mut req = agent
        .post(&d.token_endpoint)
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json");
    if o.token_auth == "client_secret_post" {
        fields.push(("client_id", &o.client_id));
        fields.push(("client_secret", &secret));
    } else {
        let basic = STANDARD.encode(format!("{}:{}", enc(&o.client_id), enc(&secret)));
        req = req.header("authorization", &format!("Basic {basic}"));
    }
    let mut resp = req
        .send(&form(&fields))
        .context("asking the token endpoint")?;
    let status = resp.status();
    let text = resp.body_mut().read_to_string()?;
    if status != 200 {
        bail!(
            "the provider turned the sign-in down (HTTP {status}): {}",
            text.chars().take(200).collect::<String>()
        );
    }
    let tokens: Value = serde_json::from_str(&text).context("the token endpoint's answer")?;
    let id_token = tokens["id_token"]
        .as_str()
        .context("no ID token came back")?;
    let claims = id_claims(id_token)?;
    check_id(&claims, &d.issuer, &o.client_id, &nonce, now())?;
    let sub = claims["sub"]
        .as_str()
        .context("the ID token names no subject")?
        .to_string();
    // The name and groups: the userinfo endpoint's, else the ID token's.
    let info = match (&d.userinfo_endpoint, tokens["access_token"].as_str()) {
        (Some(url), Some(access)) => {
            let info = get_json(&agent, url, Some(access))?;
            if info["sub"].as_str() != Some(sub.as_str()) {
                bail!("the provider's userinfo is for someone else");
            }
            info
        }
        _ => claims.clone(),
    };
    let claim = |name: &str| info.get(name).or_else(|| claims.get(name));
    let name = claim(&o.username_claim)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .with_context(|| format!("the provider sent no {}", o.username_claim))?
        .to_string();
    let groups: Vec<String> = claim(&o.groups_claim)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|g| g.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if let Some(g) = &o.user_group
        && !groups.contains(g)
    {
        bail!("{name} isn't in the group {g}, which 441khz is limited to.");
    }
    let admin = o.admin_group.as_ref().map(|g| groups.contains(g));
    let id = user_for(&conn, &sub, &name, admin, o.create_users)?;
    Ok((id, next))
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The claims in a JWT, unverified (see the module notes for why that's enough here).
fn id_claims(jwt: &str) -> Result<Value> {
    let payload = jwt.split('.').nth(1).context("the ID token isn't a JWT")?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .context("the ID token isn't a JWT")?;
    serde_json::from_slice(&bytes).context("the ID token isn't a JWT")
}

fn check_id(c: &Value, issuer: &str, client_id: &str, nonce: &str, now: i64) -> Result<()> {
    if c["iss"].as_str().map(|i| i.trim_end_matches('/')) != Some(issuer.trim_end_matches('/')) {
        bail!("the ID token is from another issuer");
    }
    let aud_ok = match &c["aud"] {
        Value::String(a) => a == client_id,
        Value::Array(a) => a.iter().any(|x| x.as_str() == Some(client_id)),
        _ => false,
    };
    if !aud_ok {
        bail!("the ID token is for another client");
    }
    if c["exp"].as_i64().is_none_or(|exp| exp + 60 < now) {
        bail!("the ID token has expired");
    }
    if c["nonce"].as_str() != Some(nonce) {
        bail!("the ID token doesn't belong to this sign-in");
    }
    Ok(())
}

/// The user this person is: linked by subject, else by name the first time, else new.
fn user_for(
    conn: &Connection,
    sub: &str,
    name: &str,
    admin: Option<bool>,
    create: bool,
) -> Result<i64> {
    let linked: Option<i64> = conn
        .query_row("SELECT id FROM user WHERE oidc_subject = ?", [sub], |r| {
            r.get(0)
        })
        .optional()?;
    let id = match linked {
        Some(id) => id,
        None => {
            let named: Option<(i64, Option<String>)> = conn
                .query_row(
                    "SELECT id, oidc_subject FROM user WHERE name = ?",
                    [name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match named {
                Some((_, Some(_))) => {
                    bail!("The 441khz user {name} signs in as someone else at the provider.")
                }
                Some((id, None)) => {
                    conn.execute(
                        "UPDATE user SET oidc_subject = ? WHERE id = ?",
                        params![sub, id],
                    )?;
                    id
                }
                None if create => {
                    // No password: this user signs in through the provider only.
                    conn.execute(
                        "INSERT INTO user (name, password_hash, oidc_subject) VALUES (?, '', ?)",
                        params![name, sub],
                    )?;
                    conn.last_insert_rowid()
                }
                None => return Err(anyhow!("There's no 441khz user named {name}.")),
            }
        }
    };
    if let Some(a) = admin {
        conn.execute("UPDATE user SET admin = ? WHERE id = ?", params![a, id])?;
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn id_token_checks() {
        let good =
            json!({"iss": "https://auth/", "aud": ["khz"], "exp": 1000, "nonce": "n", "sub": "s"});
        assert!(check_id(&good, "https://auth", "khz", "n", 900).is_ok());
        assert!(check_id(&good, "https://evil", "khz", "n", 900).is_err());
        assert!(check_id(&good, "https://auth", "other", "n", 900).is_err());
        assert!(check_id(&good, "https://auth", "khz", "x", 900).is_err());
        assert!(
            check_id(&good, "https://auth", "khz", "n", 2000).is_err(),
            "expired"
        );
        let jwt = format!(
            "e30.{}.sig",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&good).unwrap())
        );
        assert_eq!(id_claims(&jwt).unwrap()["sub"], "s");
    }

    #[test]
    fn linking_users() {
        let dir = std::env::temp_dir().join(format!("khz-oidc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute(
            "INSERT INTO user (name, password_hash) VALUES ('jo', 'x')",
            [],
        )
        .unwrap();
        let jo = user_for(&conn, "sub-jo", "jo", Some(true), false).unwrap();
        assert_eq!(
            user_for(&conn, "sub-jo", "renamed", None, false).unwrap(),
            jo,
            "by subject"
        );
        let admin: bool = conn
            .query_row("SELECT admin FROM user WHERE id = ?", [jo], |r| r.get(0))
            .unwrap();
        assert!(admin);
        assert!(
            user_for(&conn, "sub-x", "jo", None, true).is_err(),
            "jo is someone else"
        );
        assert!(
            user_for(&conn, "sub-new", "new", None, false).is_err(),
            "no creating"
        );
        let new = user_for(&conn, "sub-new", "new", Some(false), true).unwrap();
        assert_ne!(new, jo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn callback_follows_the_browser() {
        let mut h = HeaderMap::new();
        h.insert("host", "10.0.0.4:4410".parse().unwrap());
        assert_eq!(
            callback_url(&h).unwrap(),
            "http://10.0.0.4:4410/auth/callback"
        );
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        h.insert("x-forwarded-host", "music.example.net".parse().unwrap());
        assert_eq!(
            callback_url(&h).unwrap(),
            "https://music.example.net/auth/callback"
        );
        h.insert("x-forwarded-host", "evil.com/x".parse().unwrap());
        assert!(callback_url(&h).is_err());
    }
}
