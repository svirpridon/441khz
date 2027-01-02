//! Who's asking: sessions, and signing in. One cookie holds a random token; the session
//! table maps it to a user.
//!
//! Signing in happens at the gateway (gateway.rs): the browser goes there with a state
//! only it knows, and comes back with a one-time code, which this server trades with the
//! gateway for whose account it is. A provider of your own works beside it (oidc.rs), and
//! `khz user signin-link` is the way in without either.

use super::{AppError, Shared, gateway, random_token};
use anyhow::{Context, Result, bail};
use axum::Form;
use axum::extract::{FromRequestParts, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

const COOKIE: &str = "khz_session";

#[derive(Debug, Clone, serde::Serialize)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub admin: bool,
}

impl FromRequestParts<Shared> for User {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, app: &Shared) -> Result<Self, Response> {
        let user = cookie(&parts.headers, COOKIE).and_then(|token| {
            let conn = app.db().ok()?;
            // "Last active" for the Users page; at most one write per session per 5 minutes.
            let _ = conn.execute(
                "UPDATE session SET last_seen = datetime('now') WHERE token = ? AND last_seen < datetime('now', '-5 minutes')",
                [token],
            );
            conn.query_row(
                "SELECT u.id, u.name, u.admin FROM session s JOIN user u ON u.id = s.user_id WHERE s.token = ?",
                [token],
                |r| Ok(User { id: r.get(0)?, name: r.get(1)?, admin: r.get(2)? }),
            )
            .optional()
            .ok()?
        });
        match user {
            Some(u) => Ok(u),
            None => Err(unauthorized(parts)),
        }
    }
}

/// Pages redirect to the login page (htmx gets told to do a full redirect); the API and
/// streams just get 401.
fn unauthorized(parts: &Parts) -> Response {
    let path = parts.uri.path();
    if path.starts_with("/api/") || path.starts_with("/stream/") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let next = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let to = format!("/login?next={}", encode(next));
    if parts.headers.contains_key("hx-request") {
        let mut r = StatusCode::OK.into_response();
        r.headers_mut().insert(
            "hx-redirect",
            HeaderValue::from_str(&to).unwrap_or(HeaderValue::from_static("/login")),
        );
        return r;
    }
    Redirect::to(&to).into_response()
}

pub(super) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then_some(v)
        })
}

pub(super) fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Only same-site paths, so the login page can't be used to bounce people elsewhere.
pub(super) fn safe_next(next: Option<&str>) -> &str {
    match next {
        Some(n) if n.starts_with('/') && !n.starts_with("//") && !n.starts_with("/\\") => n,
        _ => "/",
    }
}

/// This server's address as the browser used it (`http://10.0.0.4:4410`). The gateway only
/// sends people back to addresses an admin has set, so a forged Host gets nowhere.
pub(super) fn origin(headers: &HeaderMap) -> Result<String> {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
    let host = get("x-forwarded-host")
        .or_else(|| get("host"))
        .context("no Host header")?;
    let ok = |c: char| c.is_ascii_alphanumeric() || ".-:[]".contains(c);
    if host.is_empty() || !host.chars().all(ok) {
        bail!("odd Host header");
    }
    let proto = match get("x-forwarded-proto") {
        Some("https") => "https",
        _ => "http",
    };
    Ok(format!("{proto}://{host}"))
}

/// A cookie for this server; `age` 0 removes it.
pub(super) fn set_cookie(headers: &HeaderMap, name: &str, value: &str, age: u32) -> String {
    // Secure only when a proxy says the browser used HTTPS; plain HTTP on the LAN still works.
    let https = headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v.as_bytes() == b"https");
    format!(
        "{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{}",
        if https { "; Secure" } else { "" }
    )
}

#[derive(Deserialize)]
pub struct NextQuery {
    next: Option<String>,
}

/// The login page, perhaps with what went wrong.
pub(super) fn page(app: &Shared, next: &str, problem: Option<&str>) -> Result<Response, AppError> {
    let connected = gateway::place(&app.db()?, &app.cfg.gateway)?.is_some();
    let ctx = minijinja::context! { next, problem, connected,
    oidc => app.cfg.oidc.as_ref().map(|o| o.name.clone()) };
    let status = match problem {
        Some(_) => StatusCode::FORBIDDEN,
        None => StatusCode::OK,
    };
    Ok((status, app.render("login.html", ctx)?).into_response())
}

pub async fn login_page(
    State(app): State<Shared>,
    Query(q): Query<NextQuery>,
) -> Result<Response, AppError> {
    page(&app, safe_next(q.next.as_deref()), None)
}

/// A sign-in on its way through the gateway: `<state>.<where to go after>`, in the browser
/// that started it, so nobody can finish one in someone else's.
const PENDING: &str = "khz_signin";

/// `/auth/start`: off to the gateway.
pub async fn start(
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<NextQuery>,
) -> Result<Response, AppError> {
    let next = safe_next(q.next.as_deref());
    let Some(place) = gateway::place(&app.db()?, &app.cfg.gateway)? else {
        return page(&app, next, None);
    };
    let state = random_token()?;
    let to = format!(
        "{}/signin?server={}&return={}&state={state}",
        app.cfg.gateway,
        place.server,
        encode(&origin(&headers)?)
    );
    let held = set_cookie(&headers, PENDING, &format!("{state}.{}", encode(next)), 900);
    Ok(([(header::SET_COOKIE, held)], Redirect::to(&to)).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

/// `/auth/callback`: back from the gateway.
pub async fn callback(
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Result<Response, AppError> {
    let held = cookie(&headers, PENDING).and_then(|c| c.split_once('.'));
    let Some((_, next)) = held.filter(|(s, _)| !s.is_empty() && *s == q.state) else {
        return page(
            &app,
            "/",
            Some("That sign-in took too long or was started in another browser. Try again."),
        );
    };
    let next = decode(next);
    let next = safe_next(Some(&next)).to_string();
    let a = app.clone();
    let who = tokio::task::spawn_blocking(move || gateway::who(&a, &q.code, &q.state)).await?;
    let user = match who {
        Ok(Some(user)) => user,
        Ok(None) => {
            return page(
                &app,
                &next,
                Some(
                    "That account isn't on this 441khz, or the sign-in took too long. Try again, or ask an admin for an invite.",
                ),
            );
        }
        Err(e) => {
            eprintln!("sign-in: {e:#}");
            return page(
                &app,
                &next,
                Some("The gateway didn't answer. Try again in a minute."),
            );
        }
    };
    let mut r = start_session(&app.db()?, user, &headers, &next)?;
    r.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&set_cookie(&headers, PENDING, "", 0))?,
    );
    Ok(r)
}

/// `%41` → `A`, for what `encode` made.
pub(super) fn decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut b = s.bytes();
    while let Some(c) = b.next() {
        if c != b'%' {
            out.push(c);
            continue;
        }
        let hex: Vec<u8> = b.by_ref().take(2).collect();
        let byte = std::str::from_utf8(&hex)
            .ok()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.extend(byte);
    }
    String::from_utf8(out).unwrap_or_default()
}

/// A new session for the user: the cookie, and on to `next`.
pub(super) fn start_session(
    conn: &Connection,
    user_id: i64,
    headers: &HeaderMap,
    next: &str,
) -> Result<Response> {
    let token = random_token()?;
    conn.execute(
        "INSERT INTO session (token, user_id) VALUES (?, ?)",
        params![token, user_id],
    )?;
    let mut r = Redirect::to(next).into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&set_cookie(headers, COOKIE, &token, 31_536_000))?,
    );
    Ok(r)
}

pub async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(token) = cookie(&headers, COOKIE) {
        app.db()?
            .execute("DELETE FROM session WHERE token = ?", [token])?;
    }
    let gone = set_cookie(&headers, COOKIE, "", 0);
    Ok(([(header::SET_COOKIE, gone)], Redirect::to("/login")).into_response())
}

// ---------- in without the gateway ----------

/// `khz user signin-link`: a path that signs this user in once, within 15 minutes.
pub fn new_signin_link(conn: &Connection, name: &str) -> Result<String> {
    let user: i64 = conn
        .query_row("SELECT id FROM user WHERE name = ?", [name], |r| r.get(0))
        .optional()?
        .with_context(|| format!("no user called {name}"))?;
    let key = random_token()?;
    conn.execute("DELETE FROM signin_link WHERE expires <= unixepoch()", [])?;
    conn.execute(
        "INSERT INTO signin_link (hash, user_id, expires) VALUES (?, ?, unixepoch() + 900)",
        params![gateway::hash(&key), user],
    )?;
    Ok(format!("/signin-link?key={key}"))
}

#[derive(Deserialize)]
pub struct KeyForm {
    #[serde(default)]
    key: String,
}

/// A page with a button, so a link preview can't use the link up.
pub async fn link_page(
    State(app): State<Shared>,
    Query(q): Query<KeyForm>,
) -> Result<Response, AppError> {
    let name: Option<String> = app
        .db()?
        .query_row(
            "SELECT u.name FROM signin_link l JOIN user u ON u.id = l.user_id
             WHERE l.hash = ? AND l.expires > unixepoch()",
            [gateway::hash(&q.key)],
            |r| r.get(0),
        )
        .optional()?;
    let Some(name) = name else {
        return page(&app, "/", Some("That link has been used or has expired."));
    };
    let ctx = minijinja::context! { next => "/", connected => true, name, key => q.key };
    Ok(app.render("login.html", ctx)?.into_response())
}

pub async fn use_link(
    State(app): State<Shared>,
    headers: HeaderMap,
    Form(f): Form<KeyForm>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let user: Option<i64> = conn
        .query_row(
            "DELETE FROM signin_link WHERE hash = ? AND expires > unixepoch() RETURNING user_id",
            [gateway::hash(&f.key)],
            |r| r.get(0),
        )
        .optional()?;
    match user {
        Some(user) => Ok(start_session(&conn, user, &headers, "/")?),
        None => page(&app, "/", Some("That link has been used or has expired.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_must_stay_on_site() {
        assert_eq!(safe_next(Some("/album/x")), "/album/x");
        assert_eq!(safe_next(Some("//evil.example")), "/");
        assert_eq!(safe_next(Some("https://evil.example")), "/");
        assert_eq!(safe_next(None), "/");
    }

    #[test]
    fn cookies_parse() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; khz_session=abc; b=2"),
        );
        assert_eq!(cookie(&h, COOKIE), Some("abc"));
    }

    #[test]
    fn next_survives_the_cookie() {
        for p in ["/album/x?a=1&b=é; c", "/"] {
            assert_eq!(decode(&encode(p)), p);
        }
        assert_eq!(decode("%"), "");
    }

    #[test]
    fn origins() {
        let mut h = HeaderMap::new();
        h.insert("host", "10.0.0.4:4410".parse().unwrap());
        assert_eq!(origin(&h).unwrap(), "http://10.0.0.4:4410");
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        h.insert("x-forwarded-host", "music.example.net".parse().unwrap());
        assert_eq!(origin(&h).unwrap(), "https://music.example.net");
        h.insert("x-forwarded-host", "evil.com/x".parse().unwrap());
        assert!(origin(&h).is_err());
    }

    #[test]
    fn signin_links_need_a_user() {
        let dir = std::env::temp_dir().join(format!("khz-auth-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute("INSERT INTO user (name) VALUES ('a')", [])
            .unwrap();
        assert!(new_signin_link(&conn, "b").is_err());
        let link = new_signin_link(&conn, "a").unwrap();
        let key = link.rsplit('=').next().unwrap();
        let kept: String = conn
            .query_row("SELECT hash FROM signin_link", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, gateway::hash(key), "only a hash is kept");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
