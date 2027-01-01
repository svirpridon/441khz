//! The home side of the gateway (a Cloudflare Worker, in the separate 441khz-cloudflare
//! repo), where people sign in and where Sonos finds this server. This server keeps one
//! WebSocket open to it; Sonos's requests come down that socket and are answered by this
//! server's own router, in process. Nothing listens on the internet here, and no port
//! forward is needed.
//!
//! An admin connects the server once (setup.rs), which gives it an ID and a key there.
//! From then on it tells the gateway who its users are, where it may be signed in to and
//! which Sonos systems it can see (`sync`), and asks who came back from signing in (`who`).

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::Body,
    http::{HeaderName, HeaderValue, Request, header},
};
use futures_util::{SinkExt, StreamExt};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};
use tower::ServiceExt;

use super::Shared;

/// Response bodies go up in pieces of this size.
const CHUNK: usize = 256 * 1024;
/// Larger responses get a 502 instead (nothing on the allowed paths comes close).
const MAX_BODY: usize = 16 << 20;
/// Where the gateway says who is linking a Sonos system: only down the socket, never a
/// route of ours.
const LINK: &str = "/_gateway/link";

/// What may be reached through the gateway: Sonos (the music API, its reporting and radio
/// endpoints) and covers, by signed URL. No pages, and no audio: speakers fetch that from
/// this server on the LAN (`speaker_url`).
pub(super) fn allowed(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or("");
    p == "/smapi" || p.starts_with("/smapi/") || p.starts_with("/thumb/")
}

/// This server as its gateway knows it.
pub struct Place {
    /// Its ID there: Sonos tokens start with it.
    pub server: String,
    pub key: String,
    pub name: String,
}

/// None until an admin has connected it. By the gateway's address, so a copy of the
/// database pointed at another gateway doesn't pass for this server.
pub fn place(conn: &Connection, url: &str) -> rusqlite::Result<Option<Place>> {
    conn.query_row(
        "SELECT server, key, name FROM gateway WHERE url = ?",
        [url],
        |r| {
            Ok(Place {
                server: r.get(0)?,
                key: r.get(1)?,
                name: r.get(2)?,
            })
        },
    )
    .optional()
}

/// SHA-256, hex: what's kept of a secret that goes in a link.
pub fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A call to the gateway (`/_home/…`, JSON both ways): None when it says no (409).
pub(super) fn call(url: &str, key: &str, path: &str, body: &Value) -> Result<Option<Value>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .user_agent(format!("441khz/{}", crate::version::VERSION))
        .build()
        .into();
    let u = format!("{url}/_home/{path}");
    let mut resp = agent
        .post(&u)
        .header("authorization", &format!("Bearer {key}"))
        .header("content-type", "application/json")
        .send(&body.to_string())
        .with_context(|| format!("asking {u}"))?;
    let text = resp.body_mut().read_to_string()?;
    match resp.status().as_u16() {
        200 => Ok(Some(serde_json::from_str(&text)?)),
        409 => Ok(None),
        status => bail!("{u} answered {status}: {}", text.trim()),
    }
}

/// Someone the gateway vouches for. `user` is who they were invited here as.
#[derive(Deserialize)]
struct Person {
    account: String,
    user: i64,
    email: String,
}

/// The user a person is here: theirs already, or the one their invite was for (only while
/// that user waits for someone, so the gateway can't hand over anyone else's).
fn user_for(conn: &Connection, p: &Person) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "UPDATE user SET account = ?1, email = ?3, invited = 0
         WHERE account = ?1
            OR (id = ?2 AND invited = 1 AND account IS NULL
                AND NOT EXISTS (SELECT 1 FROM user WHERE account = ?1))
         RETURNING id",
        params![p.account, p.user, p.email],
        |r| r.get(0),
    )
    .optional()
}

/// Who came back from signing in with this one-time code: None if it's no good, or they
/// aren't a user here.
pub fn who(app: &Shared, code: &str, state: &str) -> Result<Option<i64>> {
    let conn = app.db()?;
    let url = &app.cfg.gateway;
    let Some(at) = place(&conn, url)? else {
        return Ok(None);
    };
    let Some(v) = call(
        url,
        &at.key,
        "signin",
        &json!({ "code": code, "state": state }),
    )?
    else {
        return Ok(None);
    };
    let user = user_for(&conn, &serde_json::from_value(v)?)?;
    app.link.changed.notify_one();
    Ok(user)
}

/// An invite link for a user with no account yet, for an admin to send.
pub fn invite(app: &Shared, user: i64) -> Result<String> {
    let conn = app.db()?;
    let at = place(&conn, &app.cfg.gateway)?
        .context("this 441khz isn't connected to the gateway, which makes the invite")?;
    // Not while a `sync` that hasn't heard of this user is on its way.
    let _one = app.link.sync.lock().unwrap_or_else(|p| p.into_inner());
    let (name, admin): (String, bool) = conn.query_row(
        "SELECT name, admin FROM user WHERE id = ? AND invited = 1",
        [user],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let v = call(
        &app.cfg.gateway,
        &at.key,
        "invite",
        &json!({ "user": user, "name": name, "admin": admin }),
    )?
    .context("the gateway has too many invites waiting from this server")?;
    Ok(v["url"]
        .as_str()
        .context("the gateway gave no link")?
        .to_string())
}

/// The addresses this server may be signed in to at.
pub fn addresses(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT origin FROM sign_in_address ORDER BY origin")?
        .query_map([], |r| r.get(0))?
        .collect()
}

/// Everything the gateway should know, whole each time.
fn sync(app: &Shared, households: &[String]) -> Result<()> {
    let _one = app.link.sync.lock().unwrap_or_else(|p| p.into_inner());
    let conn = app.db()?;
    let Some(at) = place(&conn, &app.cfg.gateway)? else {
        return Ok(());
    };
    let members: Vec<Value> = conn
        .prepare("SELECT account, id, admin FROM user WHERE account IS NOT NULL")?
        .query_map([], |r| {
            Ok(
                json!({ "account": r.get::<_, String>(0)?, "user": r.get::<_, i64>(1)?,
                "admin": r.get::<_, bool>(2)? }),
            )
        })?
        .collect::<rusqlite::Result<_>>()?;
    let pending: Vec<i64> = conn
        .prepare("SELECT id FROM user WHERE invited = 1 AND account IS NULL")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    call(
        &app.cfg.gateway,
        &at.key,
        "sync",
        &json!({ "name": at.name, "addresses": addresses(&conn)?, "households": households,
            "members": members, "pending": pending }),
    )?;
    Ok(())
}

/// Tell the gateway whenever something changes (`app.link.changed`) and every 6 hours,
/// when the speakers are asked again which Sonos system they're in.
pub async fn keep_synced(app: Shared) {
    let every = Duration::from_secs(6 * 60 * 60);
    let mut households: Vec<String> = Vec::new();
    let mut looked: Option<Instant> = None;
    loop {
        let look = app.cfg.speaker_url.is_some() && looked.is_none_or(|t| t.elapsed() >= every);
        let (a, had) = (app.clone(), households.clone());
        let done = tokio::task::spawn_blocking(move || {
            let list = if look { crate::upnp::households() } else { had };
            let r = sync(&a, &list);
            (list, r)
        })
        .await;
        let mut wait = every;
        if let Ok((list, r)) = done {
            if look && !list.is_empty() {
                looked = Some(Instant::now());
            }
            if look && list.is_empty() {
                wait = Duration::from_secs(30 * 60);
            }
            households = list;
            if let Err(e) = r {
                eprintln!("gateway: telling it about this server: {e:#}");
                wait = Duration::from_secs(5 * 60);
            }
        }
        tokio::select! {
            _ = app.link.changed.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// The gateway says someone confirmed linking a Sonos system to this server: note whose it
/// is, for when Sonos collects its token (smapi.rs).
fn linked(app: &Shared, body: &[u8]) -> Result<bool> {
    #[derive(Deserialize)]
    struct Linking {
        code: String,
        device: String,
        household: String,
        #[serde(flatten)]
        person: Person,
    }
    let l: Linking = serde_json::from_slice(body)?;
    if app.cfg.speaker_url.is_none() {
        return Ok(false); // no Sonos here
    }
    let conn = app.db()?;
    let Some(user) = user_for(&conn, &l.person)? else {
        return Ok(false);
    };
    conn.execute(
        "DELETE FROM sonos_link_code WHERE created_at < datetime('now', '-1 hour')",
        [],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO sonos_link_code (code, device, household, user_id, gateway)
         VALUES (?, ?, ?, ?, 1)",
        params![l.code, l.device, l.household, user],
    )?;
    app.link.changed.notify_one();
    Ok(true)
}

#[derive(Deserialize)]
struct Incoming {
    id: u64,
    method: String,
    path: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
}

#[derive(Serialize)]
struct Head {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    headers: Vec<(String, String)>,
    more: bool,
}

fn frame(head: &impl Serialize, body: &[u8]) -> Vec<u8> {
    let json = serde_json::to_vec(head).expect("plain struct");
    let mut out = Vec::with_capacity(4 + json.len() + body.len());
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(body);
    out
}

fn unframe(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
    let json = b.get(4..4 + n)?;
    Some((json, &b[4 + n..]))
}

/// Keep a connection to the gateway open for good, once this server has been connected,
/// reconnecting after a pause that grows to a minute while it keeps failing.
pub async fn run(app: Shared, router: Router) {
    let url = app.cfg.gateway.clone();
    let mut wait = 1;
    loop {
        let at = app.db().and_then(|c| Ok(place(&c, &url)?));
        let Ok(Some(at)) = at else {
            app.link.connected.notified().await;
            continue;
        };
        let started = Instant::now();
        let ended = session(&app, &router, &url, &at.key).await;
        if started.elapsed() > Duration::from_secs(60) {
            wait = 1;
        }
        match ended {
            Ok(()) => eprintln!("gateway: disconnected"),
            Err(e) if refused(&e) => {
                // Its key no longer works. It's kept and tried again now and then, in case
                // the trouble is the gateway's.
                if !app.link.refuse(true) {
                    eprintln!("gateway: it no longer knows this server (disconnected there?)");
                    super::setup::announce(&app);
                }
                wait = 600;
            }
            Err(e) => eprintln!("gateway: {e:#}"),
        }
        tokio::select! {
            _ = app.link.connected.notified() => wait = 1,
            _ = tokio::time::sleep(Duration::from_secs(wait)) => wait = (wait * 2).min(60),
        }
    }
}

fn refused(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<tungstenite::Error>(),
        Some(tungstenite::Error::Http(r)) if r.status().as_u16() == 401)
}

async fn session(app: &Shared, router: &Router, url: &str, key: &str) -> Result<()> {
    // https → wss, http → ws
    let mut req = format!("ws{}/_home/connect", url.trim_start_matches("http"))
        .into_client_request()
        .context("gateway URL")?;
    req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {key}")).context("gateway key")?,
    );
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .with_context(|| format!("connecting to {url}"))?;
    eprintln!("gateway: connected to {url}");
    app.link.refuse(false);
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            m = stream.next() => {
                let Some(m) = m else { return Ok(()) };
                heard = Instant::now();
                match m? {
                    Message::Binary(b) => {
                        let (app, router, tx) = (app.clone(), router.clone(), tx.clone());
                        tokio::spawn(async move {
                            let link = move |body: &[u8]| linked(&app, body);
                            for f in answer(router, &b, link).await {
                                if tx.send(f).await.is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    Message::Close(_) => return Ok(()),
                    _ => {} // "pong", and WebSocket pings (answered by tungstenite)
                }
            }
            Some(f) = rx.recv() => sink.send(Message::Binary(f.into())).await?,
            _ = ping.tick() => {
                if heard.elapsed() > Duration::from_secs(90) {
                    bail!("no word from the gateway for 90 s");
                }
                sink.send(Message::Text("ping".into())).await?;
            }
        }
    }
}

/// One request from the gateway, answered by the router, as the frames to send back.
async fn answer(
    router: Router,
    msg: &[u8],
    link: impl FnOnce(&[u8]) -> Result<bool>,
) -> Vec<Vec<u8>> {
    let Some((json, body)) = unframe(msg) else {
        return vec![];
    };
    let Ok(r) = serde_json::from_slice::<Incoming>(json) else {
        return vec![];
    };
    let reply = |status: u16, text: &str| {
        vec![frame(
            &Head {
                id: r.id,
                status: Some(status),
                headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())],
                more: false,
            },
            text.as_bytes(),
        )]
    };
    if r.path == LINK && r.method == "POST" {
        return match link(body) {
            Ok(true) => reply(200, "ok"),
            Ok(false) => reply(403, "Not a user here, or no Sonos"),
            Err(e) => {
                eprintln!("gateway: linking Sonos: {e:#}");
                reply(500, "Something went wrong")
            }
        };
    }
    if !allowed(&r.path) || !r.path.starts_with('/') {
        return reply(404, "Not found");
    }
    let mut req = Request::builder().method(r.method.as_str()).uri(&r.path);
    for (k, v) in &r.headers {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            req = req.header(k, v);
        }
    }
    let Ok(req) = req.body(Body::from(body.to_vec())) else {
        return reply(400, "Bad request");
    };
    let res = match router.oneshot(req).await {
        Ok(res) => res,
        Err(e) => match e {},
    };
    let status = res.status().as_u16();
    let headers = res
        .headers()
        .iter()
        .filter(|(k, _)| {
            ![
                header::CONTENT_LENGTH,
                header::TRANSFER_ENCODING,
                header::CONNECTION,
            ]
            .contains(k)
        })
        .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
        .collect();
    let Ok(bytes) = axum::body::to_bytes(res.into_body(), MAX_BODY).await else {
        return reply(502, "Response too large for the gateway");
    };
    let pieces: Vec<&[u8]> = if bytes.is_empty() {
        vec![&[]]
    } else {
        bytes.chunks(CHUNK).collect()
    };
    let last = pieces.len() - 1;
    let mut head = Head {
        id: r.id,
        status: Some(status),
        headers,
        more: last > 0,
    };
    let mut out = Vec::with_capacity(pieces.len());
    for (i, p) in pieces.into_iter().enumerate() {
        if i > 0 {
            head = Head {
                id: r.id,
                status: None,
                headers: vec![],
                more: i < last,
            };
        }
        out.push(frame(&head, p));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};

    #[test]
    fn paths() {
        for p in [
            "/smapi",
            "/smapi/reporting/v2.3/timePlayed",
            "/smapi/radio/v2.3/smapicontainer:1/context?x=1",
            "/thumb/Some%20Album?exp=1&sig=x",
        ] {
            assert!(allowed(p), "{p}");
        }
        for p in [
            "/",
            "/smapix",
            "/sonos",
            "/login",
            "/auth/callback",
            "/setup",
            "/static/app.css",
            "/stream/1",
            "/cover/a",
            "/thumb",
            "/mcp",
            "/users",
            LINK,
        ] {
            assert!(!allowed(p), "{p}");
        }
    }

    #[test]
    fn people_only_become_who_they_were_invited_as() {
        let dir = std::env::temp_dir().join(format!("khz-gateway-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (id, name, account, invited) VALUES
               (1, 'ann', 'A', 0), (2, 'bob', NULL, 1), (3, 'cat', NULL, 0), (4, 'dan', NULL, 1)",
        )
        .unwrap();
        let person = |account: &str, user| Person {
            account: account.into(),
            user,
            email: "e".into(),
        };
        let is = |account, user| user_for(&conn, &person(account, user)).unwrap();
        assert_eq!(is("A", 2), Some(1), "already someone: stays them");
        assert_eq!(is("B", 1), None, "ann is taken");
        assert_eq!(is("B", 3), None, "cat isn't waiting for anyone");
        assert_eq!(is("B", 2), Some(2));
        assert_eq!(is("C", 2), None, "once");
        assert_eq!(is("B", 4), Some(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn parse(f: &[u8]) -> (serde_json::Value, Vec<u8>) {
        let (j, b) = unframe(f).unwrap();
        (serde_json::from_slice(j).unwrap(), b.to_vec())
    }

    #[tokio::test]
    async fn answers_through_the_router() {
        let router = Router::new()
            .route(
                "/smapi",
                post(|h: axum::http::HeaderMap, b: String| async move {
                    let host = h.get("host").unwrap().to_str().unwrap().to_string();
                    (
                        [("set-cookie", "a=1".to_string()), ("x-host", host)],
                        format!("got {b}"),
                    )
                }),
            )
            .route("/smapi/big", get(|| async { "x".repeat(CHUNK * 2 + 5) }));
        let req = frame(
            &serde_json::json!({"id": 7, "method": "POST", "path": "/smapi",
                "headers": [["host", "gw.example"], ["content-type", "text/xml"]]}),
            b"hello",
        );
        let out = answer(router.clone(), &req, |_| Ok(false)).await;
        assert_eq!(out.len(), 1);
        let (h, b) = parse(&out[0]);
        assert_eq!(h["id"], 7);
        assert_eq!(h["status"], 200);
        assert_eq!(h["more"], false);
        assert_eq!(b, b"got hello");
        let headers = h["headers"].as_array().unwrap();
        assert!(headers.contains(&serde_json::json!(["set-cookie", "a=1"])));
        assert!(headers.contains(&serde_json::json!(["x-host", "gw.example"])));

        // Large bodies go in pieces.
        let req = frame(
            &serde_json::json!({"id": 8, "method": "GET", "path": "/smapi/big"}),
            b"",
        );
        let out = answer(router.clone(), &req, |_| Ok(false)).await;
        assert_eq!(out.len(), 3);
        let sizes: Vec<_> = out.iter().map(|f| parse(f)).collect();
        assert_eq!(sizes[0].0["more"], true);
        assert_eq!(sizes[1].0["more"], true);
        assert!(sizes[1].0.get("status").is_none());
        assert_eq!(sizes[2].0["more"], false);
        let total: usize = sizes.iter().map(|(_, b)| b.len()).sum();
        assert_eq!(total, CHUNK * 2 + 5);

        // Paths outside the list never reach the router.
        let req = frame(
            &serde_json::json!({"id": 9, "method": "GET", "path": "/users"}),
            b"",
        );
        let (h, _) = parse(&answer(router.clone(), &req, |_| Ok(false)).await[0]);
        assert_eq!(h["status"], 404);

        // Nor does word of who's linking: that's for `linked`, as the body says.
        let req = frame(
            &serde_json::json!({"id": 10, "method": "POST", "path": LINK}),
            b"who",
        );
        let (h, _) = parse(&answer(router, &req, |b| Ok(b == b"who")).await[0]);
        assert_eq!(h["status"], 200);
    }
}
