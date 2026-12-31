//! Logins and sessions. One cookie holding a random token; the session table maps it to
//! a user.

use super::{AppError, Shared, random_token};
use anyhow::{Result, bail};
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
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

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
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

fn encode(s: &str) -> String {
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

#[derive(Deserialize)]
pub struct NextQuery {
    next: Option<String>,
    /// Just signed out: show the page rather than going straight back to the provider.
    out: Option<String>,
}

/// What the login page offers: the provider's button (`[oidc]` in the settings), and the
/// password form unless the settings turn it off.
fn login_ctx(app: &Shared, next: &str) -> minijinja::Value {
    let o = app.cfg.oidc.as_ref();
    minijinja::context! {
        next, oidc => o.map(|o| o.label.clone()),
        passwords => o.is_none_or(|o| o.password_login),
    }
}

pub async fn login_page(
    State(app): State<Shared>,
    Query(q): Query<NextQuery>,
) -> Result<Response, AppError> {
    let next = safe_next(q.next.as_deref());
    if app.cfg.oidc.as_ref().is_some_and(|o| !o.password_login) && q.out.is_none() {
        return Ok(Redirect::to(&format!("/auth/oidc?next={}", encode(next))).into_response());
    }
    let ctx =
        minijinja::context! { ..login_ctx(&app, next), ..minijinja::context! { error => false } };
    Ok(app.render("login.html", ctx)?.into_response())
}

/// The login page saying why a sign-in through the provider didn't work.
pub(super) fn login_with_problem(app: &Shared, msg: &str) -> Result<Response, AppError> {
    let ctx =
        minijinja::context! { ..login_ctx(app, "/"), ..minijinja::context! { problem => msg } };
    Ok((StatusCode::FORBIDDEN, app.render("login.html", ctx)?).into_response())
}

#[derive(Deserialize)]
pub struct LoginForm {
    name: String,
    password: String,
    next: Option<String>,
}

pub async fn login(
    State(app): State<Shared>,
    headers: HeaderMap,
    Form(f): Form<LoginForm>,
) -> Result<Response, AppError> {
    if app.cfg.oidc.as_ref().is_some_and(|o| !o.password_login) {
        return Ok((StatusCode::FORBIDDEN, "Sign in through the provider.").into_response());
    }
    let conn = app.db()?;
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, password_hash FROM user WHERE name = ?",
            [f.name.trim()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let ok = found.as_ref().is_some_and(|(_, hash)| {
        Argon2::default()
            .verify_password(f.password.as_bytes(), hash.as_str())
            .is_ok()
    });
    let next = safe_next(f.next.as_deref()).to_string();
    let Some((user_id, _)) = found.filter(|_| ok) else {
        let ctx = minijinja::context! { ..login_ctx(&app, &next), ..minijinja::context! { error => true, name => f.name } };
        return Ok((StatusCode::UNAUTHORIZED, app.render("login.html", ctx)?).into_response());
    };
    Ok(start_session(&conn, user_id, &headers, &next)?)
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
    // Secure only when Traefik says the browser used HTTPS; plain HTTP on the LAN still works.
    let https = headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v.as_bytes() == b"https");
    let cookie = format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000{}",
        if https { "; Secure" } else { "" }
    );
    let mut r = Redirect::to(next).into_response();
    r.headers_mut()
        .insert(header::SET_COOKIE, HeaderValue::from_str(&cookie)?);
    Ok(r)
}

pub async fn logout(State(app): State<Shared>, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(token) = cookie(&headers, COOKIE) {
        app.db()?
            .execute("DELETE FROM session WHERE token = ?", [token])?;
    }
    let mut r = Redirect::to("/login?out=1").into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("khz_session=; Path=/; Max-Age=0"),
    );
    Ok(r)
}

/// Create the user, or reset their password. `admin` is only changed when given.
pub fn set_password(
    conn: &Connection,
    name: &str,
    password: &str,
    admin: Option<bool>,
) -> Result<bool> {
    if name.trim().is_empty() {
        bail!("the user name is empty");
    }
    if password.chars().count() < 8 {
        bail!("use a password of at least 8 characters");
    }
    let hash = Argon2::default()
        .hash_password(password.as_bytes())
        .map_err(|e| anyhow::anyhow!("hashing: {e}"))?
        .to_string();
    let existed: bool =
        conn.query_row("SELECT count(*) FROM user WHERE name = ?", [name], |r| {
            r.get(0)
        })?;
    conn.execute(
        "INSERT INTO user (name, password_hash, admin) VALUES (?1, ?2, coalesce(?3, 0))
         ON CONFLICT (name) DO UPDATE SET password_hash = ?2, admin = coalesce(?3, admin)",
        params![name, hash, admin],
    )?;
    if !existed {
        // Everyone starts with their own Library (main collection), guided from the whole library.
        conn.execute(
            "INSERT INTO collection (name, owner, main, guided, guide_since)
             SELECT 'Library', id, 1, 1, datetime('now') FROM user WHERE name = ?",
            [name],
        )?;
    }
    if existed {
        // A new password signs out every old session.
        conn.execute(
            "DELETE FROM session WHERE user_id = (SELECT id FROM user WHERE name = ?)",
            [name],
        )?;
    }
    Ok(!existed)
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
}
