//! Sonos speakers on the LAN, over UPnP (port 1400): find them (SSDP, then the zone
//! group topology from any one), see what each room plays, and control it: play,
//! pause, next, group volume, start one of our programs, and group or ungroup speakers.
//!
//! Blocking (ureq and a UDP socket); call from `spawn_blocking`.

use anyhow::{Context, Result, bail};
use std::net::UdpSocket;
use std::time::{Duration, Instant};

const SSDP: &str = "239.255.255.250:1900";
const AV: &str = "/MediaRenderer/AVTransport/Control";
const GROUP_RC: &str = "/MediaRenderer/GroupRenderingControl/Control";
const TOPOLOGY: &str = "/ZoneGroupTopology/Control";

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(4)))
        .http_status_as_error(false)
        .build()
        .into()
}

pub fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The text of the first `<name …>…</name>` (namespace prefixes allowed), unescaped once.
pub fn tag(xml: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = xml[from..].find('<').map(|i| i + from) {
        let rest = &xml[i + 1..];
        let end = rest.find(['>', ' ', '/'])?;
        let full = &rest[..end];
        let local = full.rsplit(':').next().unwrap_or(full);
        if local == name && !full.starts_with('/') {
            let open_end = rest.find('>')? + i + 2;
            if xml[..open_end].ends_with("/>") {
                return Some(String::new());
            }
            let close = format!("</{full}>");
            let stop = xml[open_end..].find(&close)? + open_end;
            return Some(unescape(&xml[open_end..stop]));
        }
        from = i + 1;
    }
    None
}

/// An attribute's value within `elem` (the text of one start tag).
pub fn attr(elem: &str, name: &str) -> Option<String> {
    let key = format!(" {name}=\"");
    let i = elem.find(&key)? + key.len();
    let j = elem[i..].find('"')? + i;
    Some(unescape(&elem[i..j]))
}

/// One UPnP action; the response body.
pub fn call(
    ip: &str,
    path: &str,
    service: &str,
    action: &str,
    args: &[(&str, &str)],
) -> Result<String> {
    let body: String = args
        .iter()
        .map(|(k, v)| format!("<{k}>{}</{k}>", esc(v)))
        .collect();
    let envelope = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"urn:schemas-upnp-org:service:{service}:1\">{body}</u:{action}></s:Body></s:Envelope>"
    );
    let mut resp = agent()
        .post(&format!("http://{ip}:1400{path}"))
        .header("content-type", "text/xml; charset=\"utf-8\"")
        .header(
            "soapaction",
            &format!("\"urn:schemas-upnp-org:service:{service}:1#{action}\""),
        )
        .send(&envelope)
        .with_context(|| format!("{action} on {ip}"))?;
    let status = resp.status();
    let text = resp.body_mut().read_to_string()?;
    if status != 200 {
        let code = tag(&text, "errorCode").unwrap_or_default();
        bail!("{action} on {ip}: HTTP {status} (UPnP error {code})");
    }
    Ok(text)
}

/// The Sonos household a speaker belongs to (`Sonos_…`).
pub fn household(ip: &str) -> Result<String> {
    let x = call(
        ip,
        "/DeviceProperties/Control",
        "DeviceProperties",
        "GetHouseholdID",
        &[],
    )?;
    tag(&x, "CurrentHouseholdID")
        .filter(|h| !h.is_empty())
        .with_context(|| format!("no household from {ip}"))
}

/// The Sonos households of the speakers on this network.
pub fn households() -> Vec<String> {
    let mut out: Vec<String> = search(Duration::from_secs(2))
        .iter()
        .filter_map(|ip| household(ip).ok())
        .collect();
    out.sort();
    out.dedup();
    out
}

// ---------- finding the rooms ----------

/// Speaker IPs that answer an SSDP search within `wait`.
pub fn search(wait: Duration) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return found;
    };
    let msg = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\n\
               MX: 1\r\nST: urn:schemas-upnp-org:device:ZonePlayer:1\r\n\r\n";
    let _ = sock.send_to(msg.as_bytes(), SSDP);
    let end = Instant::now() + wait;
    let mut buf = [0u8; 2048];
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        if left.is_zero() || sock.set_read_timeout(Some(left)).is_err() {
            break;
        }
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            break;
        };
        let text = String::from_utf8_lossy(&buf[..n]);
        if text.contains("Sonos") || text.contains("ZonePlayer") {
            let ip = from.ip().to_string();
            if !found.contains(&ip) {
                found.push(ip);
            }
        }
    }
    found
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Member {
    pub uuid: String,
    pub ip: String,
    pub name: String,
}

/// A room as Sonos plays it: a coordinator and the speakers grouped with it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Group {
    pub coordinator: Member,
    pub members: Vec<Member>,
}

impl Group {
    /// Its speakers' names, in order: `Den + Kitchen`.
    pub fn name(&self) -> String {
        self.members
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>()
            .join(" + ")
    }
}

/// The groups, from any one speaker's view of the household.
pub fn topology(ip: &str) -> Result<Vec<Group>> {
    let body = call(ip, TOPOLOGY, "ZoneGroupTopology", "GetZoneGroupState", &[])?;
    let state = tag(&body, "ZoneGroupState").context("no ZoneGroupState")?;
    parse_topology(&state)
}

pub fn parse_topology(state: &str) -> Result<Vec<Group>> {
    let mut groups = Vec::new();
    for chunk in state.split("<ZoneGroup ").skip(1) {
        let head = &chunk[..chunk.find('>').unwrap_or(chunk.len())];
        let Some(coord) = attr(&format!(" {head}"), "Coordinator") else {
            continue;
        };
        let body = chunk.split("</ZoneGroup>").next().unwrap_or("");
        let mut members = Vec::new();
        for m in body.split("<ZoneGroupMember ").skip(1) {
            let elem = format!(" {}", &m[..m.find('>').unwrap_or(m.len())]);
            // Hidden members are bonded surrounds and subs: not rooms of their own.
            if attr(&elem, "Invisible").as_deref() == Some("1") {
                continue;
            }
            let (Some(uuid), Some(loc), Some(name)) = (
                attr(&elem, "UUID"),
                attr(&elem, "Location"),
                attr(&elem, "ZoneName"),
            ) else {
                continue;
            };
            let ip = loc
                .trim_start_matches("http://")
                .split(':')
                .next()
                .unwrap_or("")
                .to_string();
            members.push(Member { uuid, ip, name });
        }
        if let Some(c) = members.iter().find(|m| m.uuid == coord).cloned() {
            groups.push(Group {
                coordinator: c,
                members,
            });
        }
    }
    sort_groups(&mut groups);
    Ok(groups)
}

/// Speakers in a group alphabetically; groups by their speakers' names in order (the
/// first, then the second for a tie, and so on), whatever their size.
pub fn sort_groups(groups: &mut [Group]) {
    let key = |m: &Member| m.name.to_lowercase();
    for g in groups.iter_mut() {
        g.members.sort_by_key(key);
    }
    groups.sort_by_cached_key(|g| g.members.iter().map(key).collect::<Vec<_>>());
}

// ---------- grouping ----------

/// Put the speaker at `ip` into the group `coordinator` (a UUID) leads.
pub fn join(ip: &str, coordinator: &str) -> Result<()> {
    call(
        ip,
        AV,
        "AVTransport",
        "SetAVTransportURI",
        &[
            ("InstanceID", "0"),
            ("CurrentURI", &format!("x-rincon:{coordinator}")),
            ("CurrentURIMetaData", ""),
        ],
    )
    .map(|_| ())
}

/// Take the speaker at `ip` out of its group: it plays on its own (and stops).
pub fn leave(ip: &str) -> Result<()> {
    call(
        ip,
        AV,
        "AVTransport",
        "BecomeCoordinatorOfStandaloneGroup",
        &[("InstanceID", "0")],
    )
    .map(|_| ())
}

/// A group's coordinator at `ip` hands the group (and what it plays) to `to` and
/// leaves it, so the music carries on in the rest of the group.
pub fn hand_over(ip: &str, to: &str) -> Result<()> {
    call(
        ip,
        AV,
        "AVTransport",
        "DelegateGroupCoordinationTo",
        &[
            ("InstanceID", "0"),
            ("NewCoordinator", to),
            ("RejoinGroup", "0"),
        ],
    )
    .map(|_| ())
}

// ---------- what a speaker is ----------

/// A speaker's model, from its device description.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Device {
    /// What Sonos calls it, e.g. `Era 100`, `Five`, `Bookshelf`.
    pub model: String,
    /// The model's icon on the speaker, e.g. `/img/icon-S39.png`.
    pub icon: Option<String>,
}

pub fn describe(ip: &str) -> Result<Device> {
    let mut resp = agent()
        .get(&format!("http://{ip}:1400/xml/device_description.xml"))
        .call()
        .with_context(|| format!("device description from {ip}"))?;
    Ok(parse_description(&resp.body_mut().read_to_string()?))
}

fn parse_description(xml: &str) -> Device {
    let model = tag(xml, "displayName")
        .filter(|m| !m.is_empty())
        .or_else(|| tag(xml, "modelName"))
        .unwrap_or_default();
    let icon = tag(xml, "iconList")
        .and_then(|l| tag(&l, "url"))
        .filter(|u| u.starts_with('/'));
    Device { model, icon }
}

/// An image the speaker serves (its icon), as bytes.
pub fn image(ip: &str, path: &str) -> Result<Vec<u8>> {
    let mut resp = agent()
        .get(&format!("http://{ip}:1400{path}"))
        .call()
        .with_context(|| format!("{path} from {ip}"))?;
    if resp.status() != 200 {
        bail!("{path} from {ip}: HTTP {}", resp.status());
    }
    Ok(resp.body_mut().with_config().limit(1 << 20).read_to_vec()?)
}

// ---------- what a room plays ----------

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct NowPlaying {
    /// PLAYING, PAUSED_PLAYBACK, STOPPED, TRANSITIONING.
    pub state: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art: Option<String>,
    /// The cloud-queue item (`q12`), when it's one of ours.
    pub item: Option<String>,
    /// What the room was started with, e.g. `x-sonosapi-radio:smapicontainer%3a1?sid=…`.
    pub source_uri: String,
    /// The `cdudn` of the source: `SA_RINCON<type>_X_#Svc<type>-<account>-Token`.
    pub source_account: String,
    pub position: u32,
    pub duration: u32,
    pub volume: Option<u8>,
}

pub fn seconds(hms: &str) -> u32 {
    hms.split(':')
        .filter_map(|p| p.parse::<u32>().ok())
        .fold(0, |a, p| a * 60 + p)
}

/// The name of what the room was started with (a station, a playlist), when it gives one.
pub fn source_title(ip: &str) -> Option<String> {
    let m = call(
        ip,
        AV,
        "AVTransport",
        "GetMediaInfo",
        &[("InstanceID", "0")],
    )
    .ok()?;
    tag(&tag(&m, "CurrentURIMetaData")?, "title").filter(|t| !t.trim().is_empty())
}

pub fn now_playing(ip: &str) -> Result<NowPlaying> {
    let inst = [("InstanceID", "0")];
    let t = call(ip, AV, "AVTransport", "GetTransportInfo", &inst)?;
    let p = call(ip, AV, "AVTransport", "GetPositionInfo", &inst)?;
    let m = call(ip, AV, "AVTransport", "GetMediaInfo", &inst)?;
    let meta = tag(&p, "TrackMetaData").unwrap_or_default();
    let source_meta = tag(&m, "CurrentURIMetaData").unwrap_or_default();
    let volume = call(
        ip,
        GROUP_RC,
        "GroupRenderingControl",
        "GetGroupVolume",
        &inst,
    )
    .ok()
    .and_then(|v| tag(&v, "CurrentVolume"))
    .and_then(|v| v.parse().ok());
    let mut now = NowPlaying {
        state: tag(&t, "CurrentTransportState").unwrap_or_default(),
        source_uri: tag(&m, "CurrentURI").unwrap_or_default(),
        source_account: tag(&source_meta, "desc").unwrap_or_default(),
        position: seconds(&tag(&p, "RelTime").unwrap_or_default()),
        duration: seconds(&tag(&p, "TrackDuration").unwrap_or_default()),
        volume,
        ..Default::default()
    };
    now.set_track(&meta, ip);
    Ok(now)
}

impl NowPlaying {
    /// Title, artist, album, cover and our queue item from a track's DIDL metadata.
    pub fn set_track(&mut self, meta: &str, ip: &str) {
        self.title = tag(meta, "title").unwrap_or_default();
        self.artist = tag(meta, "creator").unwrap_or_default();
        self.album = tag(meta, "album").unwrap_or_default();
        // Other services' covers come as a path on the speaker.
        self.art = tag(meta, "albumArtURI").filter(|a| !a.is_empty()).map(|a| {
            if a.starts_with('/') {
                format!("http://{ip}:1400{a}")
            } else {
                a
            }
        });
        self.item = tag(meta, "tiid").filter(|i| !i.is_empty());
    }
}

/// Where the speaker is in the current track and how long it is, in seconds.
pub fn position(ip: &str) -> Result<(u32, u32)> {
    let p = call(
        ip,
        AV,
        "AVTransport",
        "GetPositionInfo",
        &[("InstanceID", "0")],
    )?;
    Ok((
        seconds(&tag(&p, "RelTime").unwrap_or_default()),
        seconds(&tag(&p, "TrackDuration").unwrap_or_default()),
    ))
}

pub fn play(ip: &str) -> Result<()> {
    call(
        ip,
        AV,
        "AVTransport",
        "Play",
        &[("InstanceID", "0"), ("Speed", "1")],
    )
    .map(|_| ())
}

pub fn pause(ip: &str) -> Result<()> {
    call(ip, AV, "AVTransport", "Pause", &[("InstanceID", "0")]).map(|_| ())
}

pub fn next(ip: &str) -> Result<()> {
    call(ip, AV, "AVTransport", "Next", &[("InstanceID", "0")]).map(|_| ())
}

pub fn set_volume(ip: &str, v: u8) -> Result<()> {
    let v = v.min(100).to_string();
    // Group volume needs a snapshot of the members' levels first.
    call(
        ip,
        GROUP_RC,
        "GroupRenderingControl",
        "SnapshotGroupVolume",
        &[("InstanceID", "0")],
    )?;
    call(
        ip,
        GROUP_RC,
        "GroupRenderingControl",
        "SetGroupVolume",
        &[("InstanceID", "0"), ("DesiredVolume", &v)],
    )
    .map(|_| ())
}

/// How a Sonos household knows one linked music-service account.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    /// The service ID (`sid=`).
    pub sid: i64,
    /// The account's serial number in the household (`sn=`).
    pub serial: i64,
    /// The account part of its household ID (`Sonos_<home>_<this>`).
    pub key: String,
}

/// `sid` and `sn` from a speaker URI (`x-sonosapi-radio:…?sid=1895&flags=0&sn=154`).
pub fn uri_account(uri: &str) -> Option<(i64, i64)> {
    let q = uri.split_once('?')?.1;
    let mut sid = None;
    let mut sn = None;
    for pair in q.split('&') {
        match pair.split_once('=') {
            Some(("sid", v)) => sid = v.parse().ok(),
            Some(("sn", v)) => sn = v.parse().ok(),
            _ => {}
        }
    }
    Some((sid?, sn?))
}

/// `SA_RINCON485127_X_#Svc485127-680ac398-Token` → `680ac398`.
pub fn desc_account(desc: &str) -> Option<String> {
    let rest = desc.split("#Svc").nth(1)?;
    let mut parts = rest.split('-');
    parts.next()?;
    let key = parts.next()?;
    (!key.is_empty()).then(|| key.to_string())
}

/// Start a program (`smapicontainer:…`) on a room, then play.
pub fn start_program(ip: &str, account: &Account, program_id: &str, title: &str) -> Result<()> {
    let enc = program_id.replace(':', "%3a");
    let uri = format!(
        "x-sonosapi-radio:{enc}?sid={}&flags=0&sn={}",
        account.sid, account.serial
    );
    let kind = account.sid * 256 + 7;
    let meta = format!(
        "<DIDL-Lite xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" \
         xmlns:r=\"urn:schemas-rinconnetworks-com:metadata-1-0/\" xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\">\
         <item id=\"000c0000{enc}\" parentID=\"-1\" restricted=\"true\"><dc:title>{}</dc:title>\
         <upnp:class>object.item.audioItem.audioBroadcast</upnp:class>\
         <desc id=\"cdudn\" nameSpace=\"urn:schemas-rinconnetworks-com:metadata-1-0/\">SA_RINCON{kind}_X_#Svc{kind}-{}-Token</desc>\
         </item></DIDL-Lite>",
        esc(title),
        account.key
    );
    call(
        ip,
        AV,
        "AVTransport",
        "SetAVTransportURI",
        &[
            ("InstanceID", "0"),
            ("CurrentURI", &uri),
            ("CurrentURIMetaData", &meta),
        ],
    )?;
    play(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_lists_rooms_by_coordinator() {
        let state = r#"<ZoneGroupState><ZoneGroups><ZoneGroup Coordinator="RINCON_A" ID="x"><ZoneGroupMember UUID="RINCON_A" Location="http://10.0.0.160:1400/xml/device_description.xml" ZoneName="Kitchen"/><ZoneGroupMember UUID="RINCON_B" Location="http://10.0.0.85:1400/xml/device_description.xml" ZoneName="Living Room"><Satellite UUID="RINCON_S" Invisible="1"/></ZoneGroupMember></ZoneGroup><ZoneGroup Coordinator="RINCON_C" ID="y"><ZoneGroupMember UUID="RINCON_C" Location="http://10.0.0.208:1400/xml/device_description.xml" ZoneName="Bathroom"/></ZoneGroup></ZoneGroups></ZoneGroupState>"#;
        let g = parse_topology(state).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].coordinator.name, "Bathroom");
        assert_eq!(g[1].name(), "Kitchen + Living Room");
        assert_eq!(g[1].coordinator.ip, "10.0.0.160");
    }

    #[test]
    fn groups_sort_by_their_speakers_names() {
        let m = |n: &str| Member {
            uuid: n.into(),
            ip: String::new(),
            name: n.into(),
        };
        let g = |names: &[&str]| Group {
            coordinator: m(names[0]),
            members: names.iter().map(|n| m(n)).collect(),
        };
        let mut v = vec![
            g(&["office"]),
            g(&["Kitchen", "Den"]),
            g(&["attic"]),
            g(&["Den2", "Zoo", "Bath"]),
            g(&["Den", "Kitchen2"]),
        ];
        sort_groups(&mut v);
        let names: Vec<Vec<&str>> = v
            .iter()
            .map(|g| g.members.iter().map(|m| m.name.as_str()).collect())
            .collect();
        assert_eq!(
            names,
            vec![
                vec!["attic"],
                vec!["Bath", "Den2", "Zoo"],
                vec!["Den", "Kitchen"],
                vec!["Den", "Kitchen2"],
                vec!["office"],
            ]
        );
        // The coordinator stays the coordinator, wherever it sorts.
        assert_eq!(v[2].coordinator.name, "Kitchen");
    }

    #[test]
    fn device_descriptions_give_model_and_icon() {
        let xml = "<root><device><deviceType>urn:schemas-upnp-org:device:ZonePlayer:1</deviceType>\
            <friendlyName>10.0.0.9 - Sonos Era 100</friendlyName><modelNumber>S39</modelNumber>\
            <modelName>Sonos Era 100</modelName><displayName>Era 100</displayName>\
            <iconList><icon><id>0</id><mimetype>image/png</mimetype><width>48</width><height>48</height>\
            <url>/img/icon-S39.png</url></icon></iconList><serviceList><service><SCPDURL>/x.xml</SCPDURL></service></serviceList>\
            <roomName>Office</roomName></device></root>";
        assert_eq!(
            parse_description(xml),
            Device {
                model: "Era 100".into(),
                icon: Some("/img/icon-S39.png".into())
            }
        );
        assert_eq!(
            parse_description("<modelName>Sonos Five</modelName>"),
            Device {
                model: "Sonos Five".into(),
                icon: None
            }
        );
    }

    #[test]
    fn tags_and_accounts_parse() {
        let body = "<s:Body><u:R><CurrentURI>x-sonosapi-radio:smapicontainer%3ac1?sid=1895&amp;flags=0&amp;sn=154</CurrentURI><Empty/></u:R></s:Body>";
        let uri = tag(body, "CurrentURI").unwrap();
        assert_eq!(uri_account(&uri), Some((1895, 154)));
        assert_eq!(tag(body, "Empty").as_deref(), Some(""));
        assert_eq!(tag(body, "Missing"), None);
        let meta = r#"<item><dc:title>DJ: Mine</dc:title><desc id="cdudn">SA_RINCON485127_X_#Svc485127-680ac398-Token</desc></item>"#;
        assert_eq!(tag(meta, "title").as_deref(), Some("DJ: Mine"));
        assert_eq!(
            desc_account(&tag(meta, "desc").unwrap()).as_deref(),
            Some("680ac398")
        );
        assert_eq!(seconds("0:04:19"), 259);
    }
}
