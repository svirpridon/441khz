//! The home side of the gateway (a Cloudflare Worker, in the separate 441khz-cloudflare
//! repo): this server keeps one WebSocket open to it, and requests that reach the
//! gateway's public address come down that socket and are answered by this server's own
//! router, in process. Nothing listens on the internet here, and no port forward is
//! needed.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::Body,
    http::{HeaderName, HeaderValue, Request, header},
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tower::ServiceExt;

/// Response bodies go up in pieces of this size.
const CHUNK: usize = 256 * 1024;
/// Larger responses get a 502 instead (nothing on the allowed paths comes close).
const MAX_BODY: usize = 16 << 20;

/// What the gateway may reach: Sonos (the music API, its reporting and radio endpoints,
/// linking) and the sign-in it needs. Audio and covers don't go this way: speakers fetch
/// them from this server on the LAN (`KHZ_SPEAKER_URL`). The Worker has the same list.
pub(super) fn allowed(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or("");
    let under = |prefix: &str| {
        p == prefix
            || p.strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    under("/smapi")
        || under("/sonos")
        || p == "/login"
        || p == "/logout"
        // Signing in through the provider (Sonos account linking, with [oidc]).
        || p == "/auth/oidc"
        || p == "/auth/callback"
        || p == "/healthz"
        || p.starts_with("/static/")
        // Covers: signed URLs (or a session), checked by the handler.
        || p.starts_with("/thumb/")
}

/// A new key for the gateway (64 hex digits) and its SHA-256 (hex), which goes in the
/// gateway's `HOME_KEYS` secret. A key only lets a server use the gateway; one person's
/// servers can share one.
pub fn new_key() -> Result<(String, String)> {
    let key = super::random_token()?;
    Ok((key.clone(), key_hash(&key)))
}

static SERVER_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// This server's ID at the gateway: random, made once and kept in the data folder
/// (`gateway-server.id`). The gateway numbers servers by it within a Sonos household, and
/// Sonos tokens start with it so the gateway knows where they go.
pub fn load_server_id(data: &std::path::Path) -> Result<&'static str> {
    if let Some(id) = SERVER_ID.get() {
        return Ok(id);
    }
    let path = data.join("gateway-server.id");
    let id = match std::fs::read_to_string(&path) {
        Ok(s) if is_server_id(s.trim()) => s.trim().to_string(),
        _ => {
            let id = super::random_token()?[..16].to_string();
            std::fs::write(&path, &id).with_context(|| format!("writing {}", path.display()))?;
            id
        }
    };
    Ok(SERVER_ID.get_or_init(|| id))
}

/// This server's ID, once loaded (only when it uses the gateway).
pub fn server_id() -> Option<&'static str> {
    SERVER_ID.get().map(String::as_str)
}

fn is_server_id(s: &str) -> bool {
    s.len() == 16
        && s.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// The headers a server presents itself to the gateway with.
fn present(
    req: ureq::RequestBuilder<ureq::typestate::WithBody>,
    key: &str,
) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    req.header("authorization", &format!("Bearer {key}"))
        .header("x-khz-server", server_id().unwrap_or(""))
}

/// `wss://gateway…` → `https://gateway…` (and ws → http).
fn https_base(url: &str) -> String {
    let url = url.trim_end_matches('/');
    match url.split_once("://") {
        Some(("wss", rest)) => format!("https://{rest}"),
        Some(("ws", rest)) => format!("http://{rest}"),
        _ => url.to_string(),
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .http_status_as_error(false)
        .user_agent(format!("441khz/{}", crate::version::VERSION))
        .build()
        .into()
}

/// Tell the gateway which Sonos households this home plays on, so a Sonos system
/// linking from one of them is sent to this home's sign-in.
/// Its answer: where this server answers on the gateway, one address per household.
pub fn report_households(
    url: &str,
    key: &str,
    households: &[String],
    label: &str,
) -> Result<Vec<String>> {
    let u = format!("{}/_home/households", https_base(url));
    let mut resp = present(agent().post(&u), key)
        .header("content-type", "application/json")
        .send(&serde_json::json!({ "households": households, "label": label }).to_string())
        .with_context(|| format!("asking {u}"))?;
    #[derive(Deserialize)]
    struct Place {
        address: String,
    }
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string()?;
    if status != 200 {
        bail!("{u} answered {status}: {}", text.trim());
    }
    let places: Vec<Place> = serde_json::from_str(&text)?;
    Ok(places.into_iter().map(|p| p.address).collect())
}

/// Every 6 hours (shortly after starting, and sooner again after a failure): find this
/// home's Sonos households, from its speakers and its linked accounts, and tell the
/// gateway. Only with Sonos set up (`speaker_url`).
pub async fn households(app: super::Shared, url: String, key: String) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    let mut said: Vec<String> = Vec::new();
    loop {
        let (a, u, k) = (app.clone(), url.clone(), key.clone());
        let done = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
            let mut list = crate::upnp::households();
            let conn = a.db()?;
            let mut linked = conn.prepare("SELECT DISTINCT household FROM sonos_link")?;
            for h in linked.query_map([], |r| r.get::<_, String>(0))? {
                let h = h?;
                list.push(h.split('_').take(2).collect::<Vec<_>>().join("_"));
            }
            list.sort();
            list.dedup();
            if list.is_empty() {
                return Ok(Vec::new());
            }
            {
                // How the gateway tells servers in one household apart when asking which
                // one an account is for: the LAN address speakers stream from.
                let label = a
                    .cfg
                    .speaker_url
                    .as_deref()
                    .map(|s| {
                        s.trim_start_matches("http://")
                            .trim_start_matches("https://")
                    })
                    .unwrap_or("")
                    .to_string();
                report_households(&u, &k, &list, &label)
            }
        })
        .await;
        let wait = match done {
            Ok(Ok(at)) if at.is_empty() => {
                eprintln!("gateway: no Sonos speakers found on this network");
                30 * 60
            }
            Ok(Ok(at)) => {
                if at != said {
                    for a in &at {
                        eprintln!("gateway: answering at {a}");
                    }
                    said = at;
                }
                6 * 60 * 60
            }
            Ok(Err(e)) => {
                eprintln!("gateway: telling it this home's Sonos households: {e:#}");
                5 * 60
            }
            Err(_) => 5 * 60,
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// Claim a link code the gateway handed out, for this home (someone signed in here with
/// it): its Sonos household and device secret, or None if the gateway has no such code
/// waiting for this home (expired, claimed, or from a Sonos household this home hasn't
/// reported).
pub fn claim_link(url: &str, key: &str, code: &str) -> Result<Option<(String, String)>> {
    #[derive(Deserialize)]
    struct Claimed {
        household: String,
        device: String,
    }
    let u = format!("{}/_home/links/claim", https_base(url));
    let mut resp = present(agent().post(&u), key)
        .header("content-type", "application/json")
        .send(&serde_json::json!({ "code": code }).to_string())
        .with_context(|| format!("asking {u}"))?;
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string()?;
    match status {
        200 => {
            let c: Claimed = serde_json::from_str(&text)?;
            Ok(Some((c.household, c.device)))
        }
        409 => Ok(None),
        _ => bail!("{u} answered {status}: {}", text.trim()),
    }
}

pub fn key_hash(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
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

/// Keep a connection to the gateway at `url` (`wss://…`) open for good, reconnecting
/// after a pause that grows to a minute while it keeps failing.
pub async fn run(router: Router, url: String, key: String) {
    let mut wait = 1;
    loop {
        let started = Instant::now();
        match session(&router, &url, &key).await {
            Ok(()) => eprintln!("gateway: disconnected"),
            Err(e) => eprintln!("gateway: {e:#}"),
        }
        if started.elapsed() > Duration::from_secs(60) {
            wait = 1;
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(60);
    }
}

async fn session(router: &Router, url: &str, key: &str) -> Result<()> {
    let mut req = format!("{}/_home/connect", url.trim_end_matches('/'))
        .into_client_request()
        .context("gateway URL")?;
    req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {key}")).context("gateway key")?,
    );
    req.headers_mut().insert(
        "x-khz-server",
        HeaderValue::from_str(server_id().context("no server ID")?)?,
    );
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .with_context(|| format!("connecting to {url}"))?;
    eprintln!("gateway: connected to {url}");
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
                        let (router, tx) = (router.clone(), tx.clone());
                        tokio::spawn(async move {
                            for f in answer(router, &b).await {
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
async fn answer(router: Router, msg: &[u8]) -> Vec<Vec<u8>> {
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
    fn addresses() {
        assert_eq!(
            https_base("wss://gateway.441khz.net/"),
            "https://gateway.441khz.net"
        );
        assert_eq!(https_base("ws://127.0.0.1:8787"), "http://127.0.0.1:8787");
    }

    #[test]
    fn paths() {
        for p in [
            "/smapi",
            "/smapi/reporting/v2.3/timePlayed",
            "/smapi/radio/v2.3/smapicontainer:1/context?x=1",
            "/sonos",
            "/sonos/link?code=abc",
            "/login",
            "/static/app.css",
            "/thumb/Some%20Album?exp=1&sig=x",
        ] {
            assert!(allowed(p), "{p}");
        }
        for p in [
            "/",
            "/smapix",
            "/sonoslink",
            "/stream/1",
            "/cover/a",
            "/thumb",
            "/mcp",
            "/users",
            "/history",
            "/speakers",
            "/login/x",
        ] {
            assert!(!allowed(p), "{p}");
        }
    }

    #[test]
    fn keys_and_ids() {
        let (key, hash) = new_key().unwrap();
        assert_eq!((key.len(), hash.len()), (64, 64));
        assert_eq!(key_hash(&key), hash);
        assert!(is_server_id("0123456789abcdef"));
        assert!(!is_server_id("0123456789ABCDEF") && !is_server_id("0123"));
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
            .route("/sonos/big", get(|| async { "x".repeat(CHUNK * 2 + 5) }));
        let req = frame(
            &serde_json::json!({"id": 7, "method": "POST", "path": "/smapi",
                "headers": [["host", "gw.example"], ["content-type", "text/xml"]]}),
            b"hello",
        );
        let out = answer(router.clone(), &req).await;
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
            &serde_json::json!({"id": 8, "method": "GET", "path": "/sonos/big"}),
            b"",
        );
        let out = answer(router.clone(), &req).await;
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
        let (h, _) = parse(&answer(router, &req).await[0]);
        assert_eq!(h["status"], 404);
    }
}
