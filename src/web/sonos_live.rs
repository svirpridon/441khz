//! Sonos as it is right now, kept in memory from the speakers' own UPnP events instead
//! of asking them on every page. Each speaker is subscribed for its AVTransport (what it
//! plays), GroupRenderingControl (group volume) and ZoneGroupTopology (the household's
//! groups); it sends a NOTIFY to `/upnp/notify/<uuid>/<service>` on this server (the LAN
//! address in `speaker_url`; the gateway never passes it) whenever one changes, and once
//! right after subscribing. Subscriptions are renewed before they lapse and re-made when a
//! speaker comes, goes or moves address. Actions on speakers wait for the event that
//! shows they took (`wait_until`).
//!
//! Until events arrive (or if they can't: no `speaker_url`), the Sonos page asks the
//! speakers directly, as it always did.

use crate::upnp::{self, Group, NowPlaying};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Each speaker's services we follow: (short name, event path).
const SERVICES: [(&str, &str); 3] = [
    ("avt", "/MediaRenderer/AVTransport/Event"),
    ("grc", "/MediaRenderer/GroupRenderingControl/Event"),
    ("zgt", "/ZoneGroupTopology/Event"),
];
/// How long we ask a subscription to last, and renew this long before it ends.
const LEASE: u64 = 1800;
const RENEW_BEFORE: Duration = Duration::from_secs(300);
/// How often the upkeep looks at subscriptions (and finds new speakers).
const UPKEEP: Duration = Duration::from_secs(30);

struct Sub {
    sid: String,
    ip: String,
    until: Instant,
}

#[derive(Default)]
struct Live {
    /// Where speakers send events: `http://<server>:<port>`.
    callback: String,
    /// Each speaker's latest view of the household (some older ones lag; the fullest wins).
    views: HashMap<String, Vec<Group>>,
    /// What each speaker plays (meaningful for a group's coordinator), and when its
    /// position was read.
    players: HashMap<String, (NowPlaying, Instant)>,
    subs: HashMap<(String, &'static str), Sub>,
    /// Speakers an event has come from, and how many the log last said.
    heard: std::collections::HashSet<String>,
    heard_logged: usize,
}

static LIVE: LazyLock<(Mutex<Live>, Condvar)> =
    LazyLock::new(|| (Mutex::new(Live::default()), Condvar::new()));

fn fullest(views: &HashMap<String, Vec<Group>>) -> Vec<Group> {
    super::rooms::pick_fullest(views.values().cloned().collect())
}

/// The household's groups, once events have told us (None: ask the speakers).
pub fn groups() -> Option<Vec<Group>> {
    let live = LIVE.0.lock().unwrap();
    (!live.views.is_empty()).then(|| fullest(&live.views))
}

/// What a group's coordinator plays, with the position moved on by the time since it was
/// read (None: no event from it yet).
pub fn now(uuid: &str) -> Option<NowPlaying> {
    let live = LIVE.0.lock().unwrap();
    let (n, at) = live.players.get(uuid)?;
    let mut n = n.clone();
    if n.state == "PLAYING" && n.duration > 0 {
        n.position = (n.position + at.elapsed().as_secs() as u32).min(n.duration);
    }
    Some(n)
}

/// Wait (up to `timeout`) until `ready` holds for the groups and players; false if it
/// never did. Every event wakes it to look again.
pub fn wait_until(
    timeout: Duration,
    ready: impl Fn(&[Group], &dyn Fn(&str) -> Option<NowPlaying>) -> bool,
) -> bool {
    let (lock, cv) = &*LIVE;
    let deadline = Instant::now() + timeout;
    let mut live = lock.lock().unwrap();
    loop {
        if !live.views.is_empty() {
            let gs = fullest(&live.views);
            let players = &live.players;
            let get = |u: &str| players.get(u).map(|p| p.0.clone());
            if ready(&gs, &get) {
                return true;
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        live = cv.wait_timeout(live, left).unwrap().0;
    }
}

/// Start following the speakers, sending events to `callback` (this server's LAN address).
pub fn start(callback: &str) {
    LIVE.0.lock().unwrap().callback = callback.trim_end_matches('/').to_string();
    std::thread::spawn(|| {
        loop {
            if let Err(e) = upkeep() {
                eprintln!("sonos events: {e:#}");
            }
            std::thread::sleep(UPKEEP);
        }
    });
}

/// Subscribe every speaker we know to what we follow, renew what's about to lapse, and
/// drop what belongs to speakers that left.
fn upkeep() -> Result<()> {
    let (callback, known) = {
        let mut live = LIVE.0.lock().unwrap();
        if live.heard.len() != live.heard_logged {
            eprintln!("sonos events: hearing from {} speakers", live.heard.len());
            live.heard_logged = live.heard.len();
        }
        (live.callback.clone(), fullest(&live.views))
    };
    // No events yet: find the speakers by asking.
    let groups = if known.is_empty() {
        super::rooms::discover()
    } else {
        known
    };
    let members: Vec<upnp::Member> = groups.into_iter().flat_map(|g| g.members).collect();
    let mut todo: Vec<(upnp::Member, &'static str, &'static str, Option<String>)> = Vec::new();
    {
        let mut live = LIVE.0.lock().unwrap();
        live.subs
            .retain(|(uuid, _), _| members.iter().any(|m| &m.uuid == uuid));
        for m in &members {
            for (svc, path) in SERVICES {
                match live.subs.get(&(m.uuid.clone(), svc)) {
                    Some(s) if s.ip == m.ip && s.until > Instant::now() + RENEW_BEFORE => {}
                    Some(s) if s.ip == m.ip => {
                        todo.push((m.clone(), svc, path, Some(s.sid.clone())))
                    }
                    _ => todo.push((m.clone(), svc, path, None)),
                }
            }
        }
    }
    // Talk to the speakers outside the lock: events may arrive meanwhile.
    let (asked, mut made) = (todo.len(), 0);
    for (m, svc, path, sid) in todo {
        let result = match &sid {
            Some(sid) => subscribe(&m.ip, path, &[("SID", sid)]).or_else(|_| {
                // A lapsed subscription can't be renewed: make a new one.
                let cb = format!("<{callback}/upnp/notify/{}/{svc}>", m.uuid);
                subscribe(&m.ip, path, &[("CALLBACK", &cb), ("NT", "upnp:event")])
            }),
            None => {
                let cb = format!("<{callback}/upnp/notify/{}/{svc}>", m.uuid);
                subscribe(&m.ip, path, &[("CALLBACK", &cb), ("NT", "upnp:event")])
            }
        };
        match result {
            Ok((sid, secs)) => {
                made += 1;
                LIVE.0.lock().unwrap().subs.insert(
                    (m.uuid.clone(), svc),
                    Sub {
                        sid,
                        ip: m.ip.clone(),
                        until: Instant::now() + Duration::from_secs(secs),
                    },
                );
            }
            Err(e) => eprintln!("sonos events: {} {svc}: {e:#}", m.name),
        }
    }
    if asked > 0 {
        eprintln!(
            "sonos events: {made} of {asked} subscriptions made or renewed ({} speakers)",
            members.len()
        );
    }
    Ok(())
}

/// SUBSCRIBE (or renew), as UPnP's GENA asks: the subscription's ID and lease in seconds.
fn subscribe(ip: &str, path: &str, headers: &[(&str, &str)]) -> Result<(String, u64)> {
    let addr = (ip, 1400).to_socket_addrs()?.next().context("no address")?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    tcp.set_read_timeout(Some(Duration::from_secs(4)))?;
    let mut req = format!("SUBSCRIBE {path} HTTP/1.1\r\nHOST: {ip}:1400\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "TIMEOUT: Second-{LEASE}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    ));
    tcp.write_all(req.as_bytes())?;
    let mut resp = String::new();
    tcp.read_to_string(&mut resp)?;
    parse_subscribe_reply(&resp)
}

fn parse_subscribe_reply(resp: &str) -> Result<(String, u64)> {
    let mut lines = resp.split("\r\n");
    let status = lines.next().unwrap_or("");
    if !status.split(' ').nth(1).is_some_and(|c| c == "200") {
        bail!("{status}");
    }
    let (mut sid, mut secs) = (None, LEASE);
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            match k.trim().to_ascii_uppercase().as_str() {
                "SID" => sid = Some(v.trim().to_string()),
                "TIMEOUT" => {
                    secs = v
                        .trim()
                        .trim_start_matches("Second-")
                        .parse()
                        .unwrap_or(LEASE)
                }
                _ => {}
            }
        }
    }
    Ok((sid.context("no SID")?, secs))
}

/// `<Name val="…"/>` in an event's LastChange.
fn val(xml: &str, name: &str) -> Option<String> {
    let start = xml.find(&format!("<{name} "))?;
    let elem = &xml[start..];
    upnp::attr(&elem[..elem.find('>')?], "val")
}

/// A NOTIFY from a speaker: apply it if it's from a subscription of ours. False if not.
pub fn notify(uuid: &str, service: &str, sid: &str, body: &str) -> bool {
    let (lock, cv) = &*LIVE;
    let mut live = lock.lock().unwrap();
    let Some(svc) = SERVICES.iter().map(|s| s.0).find(|s| *s == service) else {
        return false;
    };
    let ip = match live.subs.get(&(uuid.to_string(), svc)) {
        Some(s) if s.sid == sid => s.ip.clone(),
        _ => return false,
    };
    live.heard.insert(uuid.to_string());
    let mut reread = false;
    match svc {
        "zgt" => {
            if let Some(state) = upnp::tag(body, "ZoneGroupState")
                && let Ok(groups) = upnp::parse_topology(&state)
            {
                live.views.insert(uuid.to_string(), groups);
            }
        }
        "grc" => {
            if let Some(v) = upnp::tag(body, "GroupVolume").and_then(|v| v.parse().ok()) {
                let p = live
                    .players
                    .entry(uuid.to_string())
                    .or_insert_with(|| (NowPlaying::default(), Instant::now()));
                p.0.volume = Some(v);
            }
        }
        _ => {
            let Some(change) = upnp::tag(body, "LastChange") else {
                return true;
            };
            let p = live
                .players
                .entry(uuid.to_string())
                .or_insert_with(|| (NowPlaying::default(), Instant::now()));
            let before = (p.0.state.clone(), p.0.title.clone(), p.0.item.clone());
            if let Some(s) = val(&change, "TransportState") {
                p.0.state = s;
            }
            if let Some(meta) = val(&change, "CurrentTrackMetaData") {
                p.0.set_track(&meta, &ip);
            }
            if let Some(d) = val(&change, "CurrentTrackDuration") {
                p.0.duration = upnp::seconds(&d);
            }
            if let Some(u) = val(&change, "AVTransportURI") {
                p.0.source_uri = u;
            }
            if let Some(m) = val(&change, "AVTransportURIMetaData") {
                p.0.source_account = upnp::tag(&m, "desc").unwrap_or_default();
            }
            // A new track or a pause/play: read the position once (it isn't evented).
            reread = before != (p.0.state.clone(), p.0.title.clone(), p.0.item.clone());
        }
    }
    drop(live);
    cv.notify_all();
    if reread {
        let (uuid, ip) = (uuid.to_string(), ip);
        std::thread::spawn(move || {
            if let Ok((pos, dur)) = upnp::position(&ip) {
                let mut live = LIVE.0.lock().unwrap();
                if let Some(p) = live.players.get_mut(&uuid) {
                    p.0.position = pos;
                    if dur > 0 {
                        p.0.duration = dur;
                    }
                    p.1 = Instant::now();
                }
            }
        });
    }
    true
}

/// `NOTIFY /upnp/notify/<uuid>/<service>`: an event from a speaker. Not signed in (a
/// speaker can't); only a subscription ID we were given is accepted.
pub async fn post(
    axum::extract::Path((uuid, service)): axum::extract::Path<(String, String)>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: String,
) -> axum::http::StatusCode {
    use axum::http::StatusCode;
    if method.as_str() != "NOTIFY" {
        return StatusCode::METHOD_NOT_ALLOWED;
    }
    let sid = headers
        .get("sid")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if notify(&uuid, &service, sid, &body) {
        StatusCode::OK
    } else {
        StatusCode::PRECONDITION_FAILED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscribe_replies_and_event_values_parse() {
        let r = "HTTP/1.1 200 OK\r\nSERVER: Linux UPnP/1.0 Sonos/80.1\r\nSID: uuid:RINCON_X_sub0000001\r\nTIMEOUT: Second-1800\r\n\r\n";
        assert_eq!(
            parse_subscribe_reply(r).unwrap(),
            ("uuid:RINCON_X_sub0000001".into(), 1800)
        );
        assert!(parse_subscribe_reply("HTTP/1.1 412 Precondition Failed\r\n\r\n").is_err());
        let change = r#"<Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT/"><InstanceID val="0"><TransportState val="PLAYING"/><CurrentTrackDuration val="0:04:11"/><CurrentTrackMetaData val="&lt;DIDL-Lite&gt;&lt;item&gt;&lt;dc:title&gt;Happy Nation&lt;/dc:title&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;"/></InstanceID></Event>"#;
        assert_eq!(val(change, "TransportState").as_deref(), Some("PLAYING"));
        assert_eq!(
            upnp::seconds(&val(change, "CurrentTrackDuration").unwrap()),
            251
        );
        assert_eq!(
            upnp::tag(&val(change, "CurrentTrackMetaData").unwrap(), "title").as_deref(),
            Some("Happy Nation")
        );
        assert_eq!(val(change, "Missing"), None);
    }

    #[test]
    fn events_only_count_from_our_subscriptions() {
        {
            let mut live = LIVE.0.lock().unwrap();
            live.subs.insert(
                ("RINCON_T".into(), "avt"),
                Sub {
                    sid: "uuid:good".into(),
                    ip: "10.9.9.9".into(),
                    until: Instant::now() + Duration::from_secs(60),
                },
            );
        }
        let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>&lt;Event&gt;&lt;InstanceID val="0"&gt;&lt;TransportState val="PAUSED_PLAYBACK"/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"#;
        assert!(!notify("RINCON_T", "avt", "uuid:forged", body));
        assert!(now("RINCON_T").is_none());
        assert!(notify("RINCON_T", "avt", "uuid:good", body));
        assert_eq!(now("RINCON_T").unwrap().state, "PAUSED_PLAYBACK");
        assert!(!notify("RINCON_T", "nope", "uuid:good", body));
    }
}
