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
        || p == "/healthz"
        || p.starts_with("/static/")
        // Covers: signed URLs (or a session), checked by the handler.
        || p.starts_with("/thumb/")
}

/// A new home key, `<home>.<secret>`, and the SHA-256 (hex) of the whole key, which the
/// gateway is given in its `HOME_KEYS` secret.
pub fn new_key(home: &str) -> Result<(String, String)> {
    if home.is_empty()
        || home.len() > 40
        || !home
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        bail!("a home name is 1–40 of a-z, 0-9 and '-'");
    }
    let key = format!("{home}.{}", super::random_token()?);
    Ok((key.clone(), key_hash(&key)))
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
            "/rooms",
            "/login/x",
        ] {
            assert!(!allowed(p), "{p}");
        }
    }

    #[test]
    fn keys() {
        let (key, hash) = new_key("home-1").unwrap();
        assert!(key.starts_with("home-1."));
        assert_eq!(hash.len(), 64);
        assert_eq!(key_hash(&key), hash);
        assert!(new_key("Home").is_err());
        assert!(new_key("").is_err());
        assert!(new_key("a.b").is_err());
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
