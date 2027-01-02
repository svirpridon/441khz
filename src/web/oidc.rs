//! Signing in through an OpenID Connect provider of your own (Authelia, or any other), set
//! up in the settings file's `[oidc]` table, beside signing in at the gateway. The
//! authorization code flow with PKCE: `/auth/oidc` sends the browser to the provider, and
//! the provider sends it back to `/auth/oidc/callback` with a code, which this server
//! exchanges directly with the provider. What the way back is checked against (state,
//! nonce, PKCE verifier) waits in a cookie, so only the browser that started can finish.
//! The ID token arrives over that TLS connection from the token endpoint, which OpenID
//! Connect Core §3.1.3.7 accepts in place of checking its signature; its issuer,
//! audience, expiry and nonce are still checked. The name and groups come from the
//! provider's userinfo endpoint (where Authelia puts them).
//!
//! A person is linked to a 441khz user by the provider's subject; the first time, by name
//! (`username_claim`), or from the gear to whoever is signed in. New names make a user if
//! `create_users` allows. `admin_group`, when set, decides who is an admin at every sign-in.

use super::auth::{self, User, cookie, decode, encode, safe_next, set_cookie, start_session};
use super::{AppError, Shared, random_token};
use crate::config::Oidc;
use anyhow::{Context, Result, anyhow, bail};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A sign-in must come back within this many seconds.
const PENDING_S: u32 = 600;
/// A sign-in on its way through the provider (see `Pending`).
const COOKIE: &str = "khz_oidc";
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
    for url in [&d.authorization_endpoint, &d.token_endpoint]
        .into_iter()
        .chain(&d.userinfo_endpoint)
    {
        if !crate::config::private_enough(url) {
            bail!("the provider's address {url} isn't https");
        }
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
    Ok(format!("{}/auth/oidc/callback", auth::origin(headers)?))
}

/// What the cookie holds: `<state>.<nonce>.<verifier>.<user being linked>.<where to go after>`.
#[derive(Debug, PartialEq)]
struct Pending {
    state: String,
    nonce: String,
    verifier: String,
    /// Linking the provider to this user, who was signed in; None when signing in.
    link: Option<i64>,
    next: String,
}

impl Pending {
    fn write(&self) -> String {
        format!(
            "{}.{}.{}.{}.{}",
            self.state,
            self.nonce,
            self.verifier,
            self.link.map(|u| u.to_string()).unwrap_or_default(),
            encode(&self.next)
        )
    }

    fn read(s: &str) -> Option<Pending> {
        let mut p = s.splitn(5, '.');
        let mut part = || p.next().filter(|s| !s.is_empty()).map(String::from);
        let (state, nonce, verifier) = (part()?, part()?, part()?);
        let link = match p.next()? {
            "" => None,
            id => Some(id.parse().ok()?),
        };
        let next = safe_next(Some(&decode(p.next()?))).to_string();
        Some(Pending {
            state,
            nonce,
            verifier,
            link,
            next,
        })
    }
}

#[derive(Deserialize)]
pub struct StartQuery {
    next: Option<String>,
    /// Set by the gear: link whoever is signed in, rather than sign someone in.
    link: Option<String>,
}

/// `/auth/oidc`: off to the provider.
pub async fn start(
    State(app): State<Shared>,
    user: Result<User, Response>,
    headers: HeaderMap,
    Query(q): Query<StartQuery>,
) -> Result<Response, AppError> {
    let Some(o) = app.cfg.oidc.clone() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let link = match (q.link, user) {
        (None, _) => None,
        (Some(_), Ok(u)) => Some(u.id),
        (Some(_), Err(r)) => return Ok(r),
    };
    let pending = Pending {
        state: random_token()?,
        nonce: random_token()?,
        verifier: random_token()?,
        link,
        next: safe_next(q.next.as_deref()).to_string(),
    };
    let redirect = callback_url(&headers)?;
    let client = o.client_id.clone();
    let d = match tokio::task::spawn_blocking(move || discovery(&o)).await? {
        Ok(d) => d,
        Err(e) => return problem(&app, &format!("Couldn't reach the sign-in provider: {e:#}")),
    };
    let sep = if d.authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    let to = format!(
        "{}{sep}{}",
        d.authorization_endpoint,
        form(&[
            ("response_type", "code"),
            ("client_id", &client),
            ("redirect_uri", &redirect),
            ("scope", "openid profile email groups"),
            ("state", &pending.state),
            ("nonce", &pending.nonce),
            (
                "code_challenge",
                &URL_SAFE_NO_PAD.encode(Sha256::digest(pending.verifier.as_bytes())),
            ),
            ("code_challenge_method", "S256"),
        ])
    );
    let held = set_cookie(&headers, COOKIE, &pending.write(), PENDING_S);
    Ok(([(header::SET_COOKIE, held)], Redirect::to(&to)).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// `/auth/oidc/callback`: back from the provider.
pub async fn callback(
    State(app): State<Shared>,
    user: Result<User, Response>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Result<Response, AppError> {
    let Some(o) = app.cfg.oidc.clone() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let held = cookie(&headers, COOKIE).and_then(Pending::read);
    let Some(p) = held.filter(|p| Some(&p.state) == q.state.as_ref()) else {
        return problem(
            &app,
            "That sign-in took too long or was started in another browser. Try again.",
        );
    };
    if let Some(e) = q.error {
        let why = q.error_description.unwrap_or(e);
        return problem(&app, &format!("The sign-in provider said: {why}"));
    }
    let Some(code) = q.code else {
        return problem(&app, "The sign-in provider sent nothing back.");
    };
    // Still the same person here as when linking began.
    if p.link.is_some() && user.ok().map(|u| u.id) != p.link {
        return problem(&app, "You've signed out since; sign in and try again.");
    }
    let redirect = callback_url(&headers)?;
    let (a, next) = (app.clone(), p.next.clone());
    let done = tokio::task::spawn_blocking(move || finish(&a, &o, &code, &redirect, &p)).await?;
    let mut r = match done {
        Ok(user) => {
            app.link.changed.notify_one(); // the gateway knows who's an admin
            start_session(&app.db()?, user, &headers, &next)?
        }
        Err(e) => {
            eprintln!("sign-in: {e:#}");
            problem(&app, &format!("{e:#}"))?
        }
    };
    r.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&set_cookie(&headers, COOKIE, "", 0))?,
    );
    Ok(r)
}

/// The login page with a message instead of a sign-in.
fn problem(app: &Shared, msg: &str) -> Result<Response, AppError> {
    auth::page(app, "/", Some(msg))
}

/// Exchange the code, check what comes back, and find (or make) the user.
fn finish(app: &Shared, o: &Oidc, code: &str, redirect: &str, p: &Pending) -> Result<i64> {
    let d = discovery(o)?;
    let secret = o.secret()?;
    let agent = agent();
    let mut fields = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect),
        ("code_verifier", p.verifier.as_str()),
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
    check_id(&claims, &d.issuer, &o.client_id, &p.nonce, now())?;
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
    // Subjects are only unique within a provider.
    let who = format!("{} {sub}", d.issuer.trim_end_matches('/'));
    let mut conn = app.db()?;
    let tx = conn.transaction()?;
    let id = match p.link {
        Some(id) => link(&tx, &who, id)?,
        None => user_for(&tx, &who, &name, o.create_users)?,
    };
    if let Some(admin) = admin {
        set_admin(&tx, id, admin)?;
    }
    tx.commit()?;
    Ok(id)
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

/// Who this person (`<issuer> <subject>`) is linked to already.
fn linked(conn: &Connection, who: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT id FROM user WHERE oidc = ?", [who], |r| r.get(0))
        .optional()
}

/// Link this person to a user who asked for it, in place of whoever they were linked to.
fn link(conn: &Connection, who: &str, user: i64) -> Result<i64> {
    if linked(conn, who)?.is_some_and(|id| id != user) {
        bail!("You already sign in that way as another 441khz user.");
    }
    conn.execute("UPDATE user SET oidc = ? WHERE id = ?", params![who, user])?;
    Ok(user)
}

/// The user this person is: linked already, else by name the first time, else new.
fn user_for(conn: &Connection, who: &str, name: &str, create: bool) -> Result<i64> {
    if let Some(id) = linked(conn, who)? {
        return Ok(id);
    }
    let named: Option<(i64, bool)> = conn
        .query_row(
            "SELECT id, oidc IS NOT NULL FROM user WHERE name = ?",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match named {
        Some((_, true)) => {
            bail!("The 441khz user {name} signs in as someone else at the provider.")
        }
        Some((id, false)) => link(conn, who, id),
        None if create => {
            // Playlists live in a folder named after the user, so the same rules apply.
            crate::playlist::check_name(name)
                .map_err(|e| anyhow!(format!("{e:#}").replace("playlist name", "user name")))?;
            link(conn, who, super::users::add(conn, name, false, false)?)
        }
        None => bail!("There's no 441khz user named {name}."),
    }
}

/// What the provider's groups say, except that the last admin stays one.
fn set_admin(conn: &Connection, user: i64, admin: bool) -> Result<()> {
    let n = conn.execute(
        "UPDATE user SET admin = ?1 WHERE id = ?2 AND admin <> ?1
           AND (?1 OR (SELECT count(*) FROM user WHERE admin = 1) > 1)",
        params![admin, user],
    )?;
    let is: bool = conn.query_row("SELECT admin FROM user WHERE id = ?", [user], |r| r.get(0))?;
    if n == 0 && is != admin {
        eprintln!(
            "sign-in: user {user} isn't in admin_group, but stays an admin: there's no other"
        );
    }
    Ok(())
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
        conn.execute_batch("INSERT INTO user (id, name, admin) VALUES (1, 'jo', 1), (2, 'Al', 0)")
            .unwrap();
        let admin = |id: i64| -> bool {
            conn.query_row("SELECT admin FROM user WHERE id = ?", [id], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(user_for(&conn, "i jo", "jo", false).unwrap(), 1, "by name");
        assert_eq!(user_for(&conn, "i jo", "renamed", false).unwrap(), 1);
        assert!(user_for(&conn, "i x", "jo", true).is_err(), "someone else");
        assert!(user_for(&conn, "i al", "al", false).is_err(), "no creating");
        assert!(
            user_for(&conn, "i al", "../al", true).is_err(),
            "a bad name"
        );
        assert!(link(&conn, "i jo", 2).is_err(), "jo's already");
        assert_eq!(link(&conn, "i al", 2).unwrap(), 2);
        assert_eq!(user_for(&conn, "i al", "al", true).unwrap(), 2, "linked");
        let new = user_for(&conn, "i new", "new", true).unwrap();
        let library: i64 = conn
            .query_row(
                "SELECT count(*) FROM collection WHERE owner = ? AND main",
                [new],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(library, 1, "a new user has a Library");

        set_admin(&conn, 1, false).unwrap();
        assert!(admin(1), "the last admin stays");
        set_admin(&conn, new, true).unwrap();
        set_admin(&conn, 1, false).unwrap();
        assert!(admin(new) && !admin(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_survives_the_cookie() {
        for link in [None, Some(7)] {
            let p = Pending {
                state: "s".into(),
                nonce: "n".into(),
                verifier: "v".into(),
                link,
                next: "/album/a.b?c=1; d".into(),
            };
            assert_eq!(Pending::read(&p.write()).unwrap(), p);
        }
        for bad in ["", "s.n.v", "..v..%2F", "s.n.v.x.%2F"] {
            assert!(Pending::read(bad).is_none(), "{bad}");
        }
        let away = Pending::read("s.n.v..//evil.example").unwrap();
        assert_eq!(away.next, "/");
    }
}
