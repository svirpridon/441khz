//! Connecting this server to the gateway, once. Until that's done the log has a link that
//! only someone who can read it has; an admin already signed in can go straight there.
//! It shows a code, the gateway shows the same one and asks for a sign-in and a yes, and
//! the browser brings back what this server needs to collect its key.

use super::auth::{self, User};
use super::{AppError, Shared, gateway, random_token};
use anyhow::{Context, Result};
use axum::Form;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// What goes on between this server and the gateway.
pub struct Link {
    /// In the setup link; new each time the server starts.
    setup_key: String,
    /// A connection being approved.
    pairing: Mutex<Option<Pairing>>,
    /// The gateway turned this server's key away.
    refused: AtomicBool,
    /// This server was just connected.
    pub connected: Notify,
    /// Something the gateway should hear about changed.
    pub changed: Notify,
    /// Held while telling it, or making an invite.
    pub sync: Mutex<()>,
    /// Invite links made since the server started, by user, for the Users page to show.
    pub invites: Mutex<HashMap<i64, String>>,
}

struct Pairing {
    /// In the cookie of the browser that started it.
    browser: String,
    secret: String,
    user: i64,
    name: String,
    origin: String,
}

impl Link {
    pub fn new() -> Result<Link> {
        Ok(Link {
            setup_key: random_token()?,
            pairing: Mutex::new(None),
            refused: AtomicBool::new(false),
            connected: Notify::new(),
            changed: Notify::new(),
            sync: Mutex::new(()),
            invites: Mutex::new(HashMap::new()),
        })
    }

    /// Returns what it was.
    pub fn refuse(&self, now: bool) -> bool {
        self.refused.swap(now, Ordering::Relaxed)
    }
}

/// Does this server still have to be connected?
pub(super) fn needed(app: &Shared) -> Result<bool> {
    Ok(app.link.refused.load(Ordering::Relaxed)
        || gateway::place(&app.db()?, &app.cfg.gateway)?.is_none())
}

/// Put the setup link in the log.
pub fn announce(app: &Shared) {
    eprintln!(
        "441khz isn't connected to {} yet, which {} need. To set it up, open:\n    {}/setup?key={}",
        app.cfg.gateway,
        if app.cfg.oidc.is_some() {
            "signing in with Google and Sonos"
        } else {
            "signing in and Sonos"
        },
        base(&app.cfg),
        app.link.setup_key
    );
}

/// This server's address, as far as its settings say.
pub fn base(cfg: &crate::config::Config) -> String {
    if let Some(u) = &cfg.speaker_url {
        return u.clone();
    }
    let host = if cfg.listen.starts_with("0.0.0.0:") || cfg.listen.starts_with("[::]:") {
        let port = cfg.listen.rsplit(':').next().unwrap_or("4410");
        format!("<this server>:{port}")
    } else {
        cfg.listen.clone()
    };
    format!("http://{host}")
}

#[derive(Serialize)]
struct Admin {
    id: i64,
    name: String,
}

fn admins(conn: &Connection) -> rusqlite::Result<Vec<Admin>> {
    conn.prepare("SELECT id, name FROM user WHERE admin = 1 ORDER BY id")?
        .query_map([], |r| {
            Ok(Admin {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?
        .collect()
}

fn no(app: &Shared, why: &str) -> Result<Response, AppError> {
    let ctx = minijinja::context! { problem => why };
    Ok((StatusCode::FORBIDDEN, app.render("setup.html", ctx)?).into_response())
}

/// Who's setting up: whoever has the link (any admin, or the first one), or an admin signed
/// in here (themselves). None: neither, or there's nothing to set up.
fn may(app: &Shared, key: &str, user: Option<&User>) -> Result<Option<Vec<Admin>>> {
    if !needed(app)? {
        return Ok(None);
    }
    if key == app.link.setup_key {
        return Ok(Some(admins(&app.db()?)?));
    }
    Ok(user.filter(|u| u.admin).map(|u| {
        vec![Admin {
            id: u.id,
            name: u.name.clone(),
        }]
    }))
}

const NOT_YOU: &str =
    "That setup link is old, or this 441khz is already set up. Its log has the newest link.";

#[derive(Deserialize)]
pub struct SetupQuery {
    #[serde(default)]
    key: String,
}

pub async fn page(
    State(app): State<Shared>,
    user: Result<User, Response>,
    Query(q): Query<SetupQuery>,
) -> Result<Response, AppError> {
    let Some(admins) = may(&app, &q.key, user.ok().as_ref())? else {
        return no(&app, NOT_YOU);
    };
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let ctx = minijinja::context! { key => q.key, name => host.trim(), gateway => app.cfg.gateway.clone(),
    admins => minijinja::value::Serde(&admins) };
    Ok(app.render("setup.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct SetupForm {
    #[serde(default)]
    key: String,
    name: String,
    /// An admin's ID…
    user: Option<i64>,
    /// …or the name of the first one.
    user_name: Option<String>,
}

pub async fn begin(
    State(app): State<Shared>,
    user: Result<User, Response>,
    headers: HeaderMap,
    Form(f): Form<SetupForm>,
) -> Result<Response, AppError> {
    let Some(admins) = may(&app, &f.key, user.ok().as_ref())? else {
        return no(&app, NOT_YOU);
    };
    let user = if admins.is_empty() {
        let name = f.user_name.as_deref().unwrap_or("").trim();
        if let Err(e) = crate::playlist::check_name(name) {
            return no(
                &app,
                &format!("{e:#}").replace("playlist name", "user name"),
            );
        }
        super::users::add(&app.db()?, name, true, false)?
    } else {
        match admins.iter().find(|a| Some(a.id) == f.user) {
            Some(a) => a.id,
            None => return no(&app, "Pick which admin you are."),
        }
    };
    let name = match f.name.trim() {
        "" => "441khz".to_string(),
        n => n.chars().take(60).collect(),
    };
    let origin = auth::origin(&headers)?;
    let (url, body) = (
        app.cfg.gateway.clone(),
        json!({ "name": name, "origin": origin, "user": user }),
    );
    let got =
        tokio::task::spawn_blocking(move || gateway::call(&url, "", "pair/start", &body)).await?;
    let got = match got {
        Ok(Some(v)) => v,
        Ok(None) => return no(&app, "The gateway said no. Try again."),
        Err(e) => {
            eprintln!("setup: {e:#}");
            return no(&app, "The gateway didn't answer. Try again in a minute.");
        }
    };
    let text = |k: &str| -> Result<String> {
        Ok(got[k]
            .as_str()
            .with_context(|| format!("no {k} from the gateway"))?
            .to_string())
    };
    let browser = random_token()?;
    *app.link.pairing.lock().unwrap_or_else(|p| p.into_inner()) = Some(Pairing {
        browser: browser.clone(),
        secret: text("secret")?,
        user,
        name: name.clone(),
        origin,
    });
    let ctx = minijinja::context! { code => text("code")?, url => text("url")?, name };
    let held = auth::set_cookie(&headers, COOKIE, &browser, 900);
    Ok(([(header::SET_COOKIE, held)], app.render("setup.html", ctx)?).into_response())
}

/// Ties the approval to the browser that started it: someone else's yes, for a code they
/// saw, can't finish it.
const COOKIE: &str = "khz_setup";

#[derive(Deserialize)]
pub struct DoneQuery {
    #[serde(default)]
    grant: String,
}

/// `/setup/done`: back from the gateway with its yes.
pub async fn done(
    State(app): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<DoneQuery>,
) -> Result<Response, AppError> {
    let browser = auth::cookie(&headers, COOKIE).unwrap_or("").to_string();
    let pairing = {
        let mut p = app.link.pairing.lock().unwrap_or_else(|p| p.into_inner());
        p.take_if(|p| p.browser == browser)
    };
    let Some(p) = pairing else {
        return no(
            &app,
            "That took too long, or was started in another browser. Open the setup link again.",
        );
    };
    let (url, body) = (
        app.cfg.gateway.clone(),
        json!({ "secret": p.secret, "grant": q.grant }),
    );
    let got =
        tokio::task::spawn_blocking(move || gateway::call(&url, "", "pair/finish", &body)).await?;
    let got: Connected = match got {
        Ok(Some(v)) => serde_json::from_value(v)?,
        Ok(None) => {
            return no(
                &app,
                "The gateway didn't get a yes in time. Open the setup link again.",
            );
        }
        Err(e) => {
            eprintln!("setup: {e:#}");
            return no(
                &app,
                "The gateway didn't answer. Open the setup link again in a minute.",
            );
        }
    };
    let mut conn = app.db()?;
    store(&mut conn, &app.cfg, &p, &got)?;
    app.link.refuse(false);
    app.link.connected.notify_one();
    app.link.changed.notify_one();
    eprintln!("gateway: connected as {} by {}", p.name, got.email);
    Ok(auth::start_session(&conn, p.user, &headers, "/")?)
}

#[derive(Deserialize)]
struct Connected {
    id: String,
    key: String,
    account: String,
    email: String,
}

/// Keep the new ID and key. To the gateway this is a new server with one person on it, so
/// everyone else needs an invite again, and every Sonos system links again.
fn store(
    conn: &mut Connection,
    cfg: &crate::config::Config,
    p: &Pairing,
    got: &Connected,
) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO gateway (url, server, key, name) VALUES (?, ?, ?, ?)",
        params![cfg.gateway, got.id, got.key, p.name],
    )?;
    tx.execute(
        "UPDATE user SET account = NULL, email = NULL, invited = 0",
        [],
    )?;
    tx.execute(
        "UPDATE user SET account = ?, email = ? WHERE id = ?",
        params![got.account, got.email, p.user],
    )?;
    tx.execute("DELETE FROM sonos_link", [])?;
    for o in cfg.speaker_url.iter().chain([&p.origin]) {
        tx.execute("INSERT OR IGNORE INTO sign_in_address VALUES (?)", [o])?;
    }
    tx.commit()?;
    Ok(())
}

#[derive(Deserialize)]
pub struct AddressForm {
    action: String,
    address: String,
}

/// `/addresses`: where people may sign in to this server (admins).
pub async fn address(
    State(app): State<Shared>,
    user: User,
    headers: HeaderMap,
    Form(f): Form<AddressForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok((StatusCode::FORBIDDEN, "Only an admin can change that.").into_response());
    }
    let conn = app.db()?;
    let back = |k: &str, m: &str| {
        Redirect::to(&format!("/maintenance?{k}={}#sign-in", auth::encode(m))).into_response()
    };
    if f.action == "remove" {
        if auth::origin(&headers).is_ok_and(|o| o == f.address) {
            return Ok(back("err", "That's the address you're using now."));
        }
        conn.execute("DELETE FROM sign_in_address WHERE origin = ?", [&f.address])?;
    } else {
        let Some(origin) = origin_of(&f.address) else {
            return Ok(back("err", "An address looks like http://music.local:4410"));
        };
        conn.execute("INSERT OR IGNORE INTO sign_in_address VALUES (?)", [origin])?;
    }
    app.link.changed.notify_one();
    Ok(back("msg", "Sign-in addresses changed."))
}

/// `http://Music.local:80/x` → `http://music.local`, as browsers write an origin.
fn origin_of(s: &str) -> Option<String> {
    let u: axum::http::Uri = s.trim().parse().ok()?;
    let scheme = u.scheme_str().filter(|s| ["http", "https"].contains(s))?;
    let a = u.authority().filter(|a| !a.as_str().contains('@'))?;
    let port = match (scheme, a.port_u16()) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => String::new(),
        (_, Some(p)) => format!(":{p}"),
    };
    Some(format!("{scheme}://{}{port}", a.host().to_lowercase()))
}

/// For the gear: this server's name at the gateway, if it's connected.
pub(super) fn connected_as(app: &Shared, conn: &Connection) -> rusqlite::Result<Option<String>> {
    if app.link.refused.load(Ordering::Relaxed) {
        return Ok(None);
    }
    conn.query_row(
        "SELECT name FROM gateway WHERE url = ?",
        [&app.cfg.gateway],
        |r| r.get(0),
    )
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_as_browsers_write_them() {
        let o = |s| origin_of(s);
        assert_eq!(
            o(" http://10.0.0.4:4410/ ").as_deref(),
            Some("http://10.0.0.4:4410")
        );
        assert_eq!(
            o("https://Music.Example.net:443").as_deref(),
            Some("https://music.example.net")
        );
        for bad in [
            "music.local",
            "ftp://x",
            "http://a@b",
            "",
            "javascript:alert(1)",
        ] {
            assert_eq!(o(bad), None, "{bad}");
        }
    }

    #[test]
    fn connecting_keeps_the_user_and_starts_everyone_else_over() {
        let dir = std::env::temp_dir().join(format!("khz-setup-test-{}", std::process::id()));
        let mut conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (id, name, admin, account, invited) VALUES
               (1, 'ann', 1, 'old', 0), (2, 'bob', 0, 'B', 0), (3, 'cat', 0, NULL, 1);
             INSERT INTO sonos_link (token_hash, user_id, household) VALUES ('h', 1, 'Sonos_a');",
        )
        .unwrap();
        let cfg = crate::config::Config {
            source: "s".into(),
            library: "l".into(),
            data: dir.clone(),
            listen: "0.0.0.0:4410".into(),
            speaker_url: None,
            oidc: None,
            gateway: "https://g".into(),
            musicbrainz_contact: None,
            file: None,
        };
        let p = Pairing {
            browser: String::new(),
            secret: String::new(),
            user: 1,
            name: "Den".into(),
            origin: "http://a".into(),
        };
        let got = Connected {
            id: "0123456789abcdef".into(),
            key: "k".into(),
            account: "B".into(), // whoever bob was: they're ann now
            email: "e".into(),
        };
        store(&mut conn, &cfg, &p, &got).unwrap();
        let users: Vec<(i64, Option<String>, bool)> = conn
            .prepare("SELECT id, account, invited FROM user ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            users,
            [
                (1, Some("B".into()), false),
                (2, None, false),
                (3, None, false)
            ]
        );
        assert_eq!(gateway::addresses(&conn).unwrap(), ["http://a"]);
        let place = gateway::place(&conn, "https://g").unwrap().unwrap();
        assert_eq!(place.server, got.id);
        assert!(gateway::place(&conn, "https://other").unwrap().is_none());
        let links: i64 = conn
            .query_row("SELECT count(*) FROM sonos_link", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
