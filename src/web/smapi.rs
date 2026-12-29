//! `/smapi`: the Sonos Music API (SOAP), so 441khz shows up as a music service in the
//! Sonos app. Sonos's cloud calls this over public HTTPS; the speakers then fetch audio
//! and covers straight from us on the LAN (`KHZ_SPEAKER_URL`) with signed links.
//!
//! Phase 5 step 1 (the spike): anonymous, acting as the first admin. Menus: My music,
//! Library (albums → tracks) and Stations (programmed radio from the DJ). Every call is
//! logged, since what Sonos actually sends is half of what the spike is for.

use super::lists::main_collection;
use super::signed::sign;
use super::{AppError, Shared};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};

const NS: &str = "http://www.sonos.com/Services/1.1";
const PAGE_MAX: i64 = 200;

// ---------- a very small XML reader ----------

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Start tags in order: (local name, byte offset just past the tag, self-closing).
fn tags(xml: &str) -> impl Iterator<Item = (&str, usize, bool)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let start = at + xml[at..].find('<')?;
            let end = start + xml[start..].find('>')?;
            at = end + 1;
            let inner = &xml[start + 1..end];
            if inner.starts_with(['/', '?', '!']) {
                continue;
            }
            let name = inner
                .split([' ', '\t', '\r', '\n', '/'])
                .next()
                .unwrap_or("");
            let local = name.rsplit(':').next().unwrap_or(name);
            return Some((local, end + 1, inner.ends_with('/')));
        }
    })
}

/// The text of the first element called `name` (any namespace prefix).
fn field(xml: &str, name: &str) -> Option<String> {
    let (_, from, closed) = tags(xml).find(|(n, _, _)| *n == name)?;
    if closed {
        return Some(String::new());
    }
    let len = xml[from..].find('<')?;
    Some(unescape(xml[from..from + len].trim()))
}

/// The SOAP method: the first element inside Body.
fn method(xml: &str) -> Option<String> {
    let mut it = tags(xml);
    it.find(|(n, _, _)| *n == "Body")?;
    it.next().map(|(n, _, _)| n.to_string())
}

// ---------- responses ----------

fn envelope(body: String, status: StatusCode) -> Response {
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>{body}</s:Body></s:Envelope>"#
    );
    (
        status,
        [(header::CONTENT_TYPE, "text/xml; charset=utf-8")],
        xml,
    )
        .into_response()
}

fn reply(method: &str, inner: &str) -> Response {
    envelope(
        format!(r#"<{method}Response xmlns="{NS}">{inner}</{method}Response>"#),
        StatusCode::OK,
    )
}

fn fault(code: &str, text: &str) -> Response {
    eprintln!("smapi fault {code}: {text}");
    envelope(
        format!(
            "<s:Fault><faultcode>s:{code}</faultcode><faultstring>{}</faultstring></s:Fault>",
            esc(text)
        ),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
}

/// One browse entry: a container (menu, album) or a station.
struct Coll {
    id: String,
    kind: &'static str, // container | album | program
    title: String,
    artist: Option<String>,
    art: Option<String>,
}

impl Coll {
    fn xml(&self) -> String {
        let (play, browse) = match self.kind {
            "album" => (true, true),
            "program" => (true, false),
            _ => (false, true),
        };
        let mut s = format!(
            "<mediaCollection><id>{}</id><itemType>{}</itemType><title>{}</title>",
            esc(&self.id),
            self.kind,
            esc(&self.title)
        );
        if let Some(a) = &self.artist {
            s += &format!("<artist>{}</artist>", esc(a));
        }
        s += &format!("<canPlay>{play}</canPlay><canEnumerate>{browse}</canEnumerate>");
        if let Some(u) = &self.art {
            s += &format!("<albumArtURI>{}</albumArtURI>", esc(u));
        }
        s + "</mediaCollection>"
    }
}

struct Track {
    id: String,
    title: String,
    artist: String,
    album: String,
    seconds: i64,
    number: i64,
    mime: &'static str,
    art: Option<String>,
}

impl Track {
    fn xml(&self) -> String {
        let art = self
            .art
            .as_ref()
            .map(|u| format!("<albumArtURI>{}</albumArtURI>", esc(u)))
            .unwrap_or_default();
        format!(
            "<mediaMetadata><id>tr:{}</id><itemType>track</itemType><title>{}</title><mimeType>{}</mimeType>\
             <trackMetadata><artist>{}</artist><album>{}</album><duration>{}</duration>{art}\
             <trackNumber>{}</trackNumber><canPlay>true</canPlay><canSkip>true</canSkip></trackMetadata></mediaMetadata>",
            esc(&self.id),
            esc(&self.title),
            self.mime,
            esc(&self.artist),
            esc(&self.album),
            self.seconds,
            self.number
        )
    }
}

fn list(index: i64, total: i64, items: &[String]) -> String {
    format!(
        "<index>{index}</index><count>{}</count><total>{total}</total>{}",
        items.len(),
        items.concat()
    )
}

// ---------- the library as Sonos sees it ----------

struct Ctx<'a> {
    conn: &'a Connection,
    key: &'a [u8],
    speakers: &'a str,
    /// Where covers are fetched from: the phone app loads them, and iOS wants HTTPS, so
    /// the public address Sonos reached us on (through the proxy); else the LAN one.
    images: &'a str,
    user: i64,
}

/// Percent-encode each path segment, keeping the slashes.
fn path_enc(s: &str) -> String {
    s.split('/')
        .map(super::library::encode)
        .collect::<Vec<_>>()
        .join("/")
}

impl Ctx<'_> {
    fn art(&self, folder: &str) -> String {
        // A month, rounded to a day: stable URLs, so Sonos can cache the images.
        let path = format!("/thumb/{}", path_enc(folder));
        format!(
            "{}{}",
            self.images,
            sign(self.key, &path, 30 * 86_400, 86_400)
        )
    }

    fn stream(&self, track: &str) -> String {
        let path = format!("/stream/{}", path_enc(track));
        format!("{}{}", self.speakers, sign(self.key, &path, 86_400, 3_600))
    }

    /// Albums, by artist; `within` = a collection, or the whole library.
    fn albums(
        &self,
        within: Option<i64>,
        index: i64,
        count: i64,
    ) -> anyhow::Result<(i64, Vec<String>)> {
        let filter = if within.is_some() {
            "WHERE coalesce(d.release_id, d.folder) IN (SELECT album_key FROM collection_album WHERE collection_id = ?1)"
        } else {
            "WHERE ?1 IS NULL"
        };
        let total: i64 = self.conn.query_row(
            &format!(
                "SELECT count(DISTINCT coalesce(d.release_id, d.folder)) FROM disc d {filter}"
            ),
            [within],
            |r| r.get(0),
        )?;
        let rows: Vec<(String, String, Option<String>, String, bool)> = self
            .conn
            .prepare(&format!(
                "SELECT coalesce(d.release_id, d.folder) k, coalesce(min(d.album), min(d.folder)), min(d.albumartist),
                        min(d.folder), max(d.cover IS NOT NULL)
                 FROM disc d {filter} GROUP BY k
                 ORDER BY lower(coalesce(min(d.albumartistsort), min(d.albumartist), '')), min(d.date), k
                 LIMIT ?2 OFFSET ?3"
            ))?
            .query_map(params![within, count, index], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let items = rows
            .into_iter()
            .map(|(k, title, artist, folder, cover)| {
                Coll {
                    id: format!("album:{k}"),
                    kind: "album",
                    title,
                    artist,
                    art: cover.then(|| self.art(&folder)),
                }
                .xml()
            })
            .collect();
        Ok((total, items))
    }

    fn track_rows(&self, sql_where: &str, arg: &str) -> anyhow::Result<Vec<Track>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT t.id, coalesce(t.title, ''), coalesce(nullif(t.artist, ''), d.albumartist, ''),
                        coalesce(d.album, d.folder), d.folder, d.cover IS NOT NULL,
                        coalesce(t.samples, 0) / coalesce(t.sample_rate, 44100), t.position,
                        t.start_sample IS NOT NULL, t.file
                 FROM track t JOIN disc d ON d.folder = t.folder {sql_where}"
            ))?
            .query_map([arg], |r| {
                let segment: bool = r.get(8)?;
                let file: String = r.get(9)?;
                let folder: String = r.get(4)?;
                let cover: bool = r.get(5)?;
                Ok((
                    Track {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        artist: r.get(2)?,
                        album: r.get(3)?,
                        seconds: r.get(6)?,
                        number: r.get(7)?,
                        mime: mime(segment, &file),
                        art: None,
                    },
                    cover.then_some(folder),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(mut t, folder)| {
                t.art = folder.map(|f| self.art(&f));
                t
            })
            .collect())
    }

    fn album_tracks(&self, key: &str) -> anyhow::Result<Vec<Track>> {
        self.track_rows(
            "WHERE coalesce(d.release_id, d.folder) = ? ORDER BY d.medium, d.folder, t.position, t.segment",
            key,
        )
    }

    fn track(&self, id: &str) -> anyhow::Result<Option<Track>> {
        Ok(self.track_rows("WHERE t.id = ?", id)?.pop())
    }

    fn stations(&self) -> anyhow::Result<Vec<String>> {
        Ok(self
            .conn
            .prepare("SELECT id, name FROM station ORDER BY owner != ?, lower(name)")?
            .query_map([self.user], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(id, name)| {
                Coll {
                    id: format!("station:{id}"),
                    kind: "program",
                    title: name,
                    artist: None,
                    art: None,
                }
                .xml()
            })
            .collect())
    }

    /// The DJ's next songs for a station.
    fn station_tracks(&self, id: i64, count: i64) -> anyhow::Result<Option<Vec<Track>>> {
        let req = super::stations::DjRequest::new(id, count.clamp(1, 50) as usize);
        let Some(out) = super::stations::next(self.conn, self.user, &req)? else {
            return Ok(None);
        };
        let mut tracks = Vec::new();
        for item in out["items"].as_array().into_iter().flatten() {
            if let Some(t) = item["id"]
                .as_str()
                .map(|id| self.track(id))
                .transpose()?
                .flatten()
            {
                tracks.push(t);
            }
        }
        Ok(Some(tracks))
    }

    fn get_metadata(&self, id: &str, index: i64, count: i64) -> anyhow::Result<Option<String>> {
        let count = count.clamp(1, PAGE_MAX);
        let page = |all: Vec<String>| {
            let total = all.len() as i64;
            let items: Vec<String> = all
                .into_iter()
                .skip(index as usize)
                .take(count as usize)
                .collect();
            list(index, total, &items)
        };
        Ok(Some(match id.split_once(':').unwrap_or((id, "")) {
            ("root", _) => {
                let menu = |id: &str, title: &str| {
                    Coll {
                        id: id.into(),
                        kind: "container",
                        title: title.into(),
                        artist: None,
                        art: None,
                    }
                    .xml()
                };
                page(vec![
                    menu("mine", "My music"),
                    menu("stations", "Stations"),
                    menu("library", "Library"),
                ])
            }
            ("mine", _) => {
                let main = main_collection(self.conn, self.user)?.unwrap_or(-1);
                let (total, items) = self.albums(Some(main), index, count)?;
                list(index, total, &items)
            }
            ("library", _) => {
                let (total, items) = self.albums(None, index, count)?;
                list(index, total, &items)
            }
            ("stations", _) => page(self.stations()?),
            ("album", key) => page(self.album_tracks(key)?.iter().map(Track::xml).collect()),
            ("station", sid) => {
                let Some(tracks) = sid
                    .parse()
                    .ok()
                    .map(|s| self.station_tracks(s, count))
                    .transpose()?
                    .flatten()
                else {
                    return Ok(None);
                };
                let items: Vec<String> = tracks.iter().map(Track::xml).collect();
                list(0, items.len() as i64, &items)
            }
            _ => return Ok(None),
        }))
    }

    /// A menu, album or station by ID, for metadata requests about containers (the
    /// current Sonos app asks getMediaMetadata about albums too).
    fn collection(&self, id: &str) -> anyhow::Result<Option<Coll>> {
        let menu = |title: &str| Coll {
            id: id.into(),
            kind: "container",
            title: title.into(),
            artist: None,
            art: None,
        };
        Ok(match id.split_once(':').unwrap_or((id, "")) {
            ("root", _) => Some(menu("441khz")),
            ("mine", _) => Some(menu("My music")),
            ("library", _) => Some(menu("Library")),
            ("stations", _) => Some(menu("Stations")),
            ("album", key) => self
                .conn
                .query_row(
                    "SELECT coalesce(min(album), min(folder)), min(albumartist), min(folder), max(cover IS NOT NULL)
                     FROM disc WHERE coalesce(release_id, folder) = ? HAVING count(*) > 0",
                    [key],
                    |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get::<_, bool>(3)?)),
                )
                .optional()?
                .map(|(title, artist, folder, cover)| Coll {
                    id: id.into(),
                    kind: "album",
                    title,
                    artist,
                    art: cover.then(|| self.art(&folder)),
                }),
            ("station", sid) => self
                .conn
                .query_row("SELECT name FROM station WHERE id = ?", [sid], |r| r.get::<_, String>(0))
                .optional()?
                .map(|name| Coll { id: id.into(), kind: "program", title: name, artist: None, art: None }),
            _ => None,
        })
    }

    /// Changes whenever browsing could look different, so Sonos refreshes its cache.
    fn catalog_version(&self) -> anyhow::Result<String> {
        Ok(self.conn.query_row(
            "SELECT 'v2-' || (SELECT count(*) FROM track) || '-' || coalesce((SELECT max(scanned_at) FROM disc), '') || '-' ||
                    (SELECT count(*) FROM collection_album) || '-' || (SELECT count(*) FROM station)",
            [],
            |r| r.get(0),
        )?)
    }
}

/// `https://<host>` when the request came through an HTTPS proxy.
fn public_base(headers: &HeaderMap) -> Option<String> {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
    let proto = get("x-forwarded-proto")?;
    let host = get("x-forwarded-host").or_else(|| get("host"))?;
    let ok = |c: char| c.is_ascii_alphanumeric() || ".-:[]".contains(c);
    (proto == "https" && !host.is_empty() && host.chars().all(ok))
        .then(|| format!("https://{host}"))
}

/// `<tag>…</tag>` → `…`.
fn unwrap(xml: &str, tag: &str) -> String {
    xml.strip_prefix(&format!("<{tag}>"))
        .and_then(|x| x.strip_suffix(&format!("</{tag}>")))
        .unwrap_or(xml)
        .to_string()
}

fn mime(segment: bool, file: &str) -> &'static str {
    if segment {
        return "audio/wav"; // cut on the fly (see stream.rs)
    }
    match file
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        _ => "audio/flac",
    }
}

/// Anonymous for now: whoever set this up (the first admin).
fn acting_user(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT min(id) FROM user WHERE admin = 1", [], |r| r.get(0))
        .optional()
        .map(Option::flatten)
}

pub async fn get() -> &'static str {
    "441khz: Sonos Music API endpoint (POST SOAP here).\n"
}

pub async fn post(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, AppError> {
    let action = headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim_matches('"').rsplit('#').next().map(str::to_string));
    let Some(m) = action.filter(|a| !a.is_empty()).or_else(|| method(&body)) else {
        return Ok(fault("Client", "no SOAP method"));
    };
    let id = field(&body, "id").unwrap_or_default();
    let index: i64 = field(&body, "index")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .max(0);
    let count: i64 = field(&body, "count")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let extra = ["seconds", "status", "offsetMillis", "contextId", "action"]
        .iter()
        .filter_map(|f| field(&body, f).map(|v| format!(" {f}={v}")))
        .collect::<String>();
    eprintln!(
        "smapi {m} id={id:?} index={index} count={count}{extra} device={:?} ua={ua:?}",
        field(&body, "deviceId").unwrap_or_default()
    );
    let Some(speakers) = app.cfg.speaker_url.clone() else {
        return Ok(fault(
            "Server",
            "KHZ_SPEAKER_URL is not set: speakers need a LAN address to stream from",
        ));
    };
    let images = public_base(&headers).unwrap_or_else(|| speakers.clone());
    tokio::task::spawn_blocking(move || -> anyhow::Result<Response> {
        let conn = app.db()?;
        let Some(user) = acting_user(&conn)? else {
            return Ok(fault("Server", "no admin user yet"));
        };
        let cx = Ctx { conn: &conn, key: &app.sign_key, speakers: &speakers, images: &images, user };
        let track_id = id.strip_prefix("tr:").unwrap_or(&id);
        Ok(match m.as_str() {
            "getMetadata" => match cx.get_metadata(&id, index, count)? {
                Some(x) => reply(&m, &format!("<getMetadataResult>{x}</getMetadataResult>")),
                None => fault("Client.ItemNotFound", &format!("no such item: {id}")),
            },
            // The result element *is* the item: unwrap it. Containers get their collection
            // fields, which the current app reads even though the old schema says track.
            "getMediaMetadata" => {
                let inner = match cx.track(track_id)? {
                    Some(t) => Some(unwrap(&t.xml(), "mediaMetadata")),
                    None => cx.collection(&id)?.map(|c| unwrap(&c.xml(), "mediaCollection")),
                };
                match inner {
                    Some(x) => reply(&m, &format!("<getMediaMetadataResult>{x}</getMediaMetadataResult>")),
                    None => fault("Client.ItemNotFound", &format!("no such item: {id}")),
                }
            }
            "getExtendedMetadata" => {
                let item = match cx.track(track_id)? {
                    Some(t) => Some(t.xml()),
                    None => cx.collection(&id)?.map(|c| c.xml()),
                };
                match item {
                    Some(x) => reply(&m, &format!("<getExtendedMetadataResult>{x}</getExtendedMetadataResult>")),
                    None => fault("Client.ItemNotFound", &format!("no such item: {id}")),
                }
            }
            "getMediaURI" => match cx.track(track_id)? {
                Some(t) => reply(
                    &m,
                    &format!("<getMediaURIResult>{}</getMediaURIResult>", esc(&cx.stream(&t.id))),
                ),
                None => fault("Client.ItemNotFound", &format!("no such track: {id}")),
            },
            "getLastUpdate" => reply(
                &m,
                &format!(
                    "<getLastUpdateResult><catalog>{}</catalog><favorites>0</favorites><pollInterval>300</pollInterval></getLastUpdateResult>",
                    esc(&cx.catalog_version()?)
                ),
            ),
            // Play reports: logged above; turned into listening events in step 3.
            "reportPlaySeconds" => reply(
                &m,
                "<reportPlaySecondsResult><interval>30</interval></reportPlaySecondsResult>",
            ),
            "reportPlayStatus" | "setPlayedSeconds" => reply(&m, ""),
            // Sent when an account is added or removed; nothing to do.
            "reportAccountAction" => reply(&m, ""),
            other => fault("Client.NotSupported", &format!("{other} is not supported")),
        })
    })
    .await?
    .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQ: &str = r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
      <s:Header><credentials xmlns="http://www.sonos.com/Services/1.1"><deviceId>00-0E-58-AA</deviceId>
      <deviceProvider>Sonos</deviceProvider></credentials></s:Header>
      <s:Body><ns:getMetadata xmlns:ns="http://www.sonos.com/Services/1.1"><ns:id>album:a&amp;b</ns:id>
      <ns:index>0</ns:index><ns:count>100</ns:count><ns:recursive/></ns:getMetadata></s:Body></s:Envelope>"#;

    #[test]
    fn reads_soap_requests() {
        assert_eq!(method(REQ).as_deref(), Some("getMetadata"));
        assert_eq!(field(REQ, "id").as_deref(), Some("album:a&b"));
        assert_eq!(field(REQ, "count").as_deref(), Some("100"));
        assert_eq!(field(REQ, "deviceId").as_deref(), Some("00-0E-58-AA"));
        assert_eq!(field(REQ, "recursive").as_deref(), Some(""));
        assert_eq!(field(REQ, "missing"), None);
    }

    #[test]
    fn writes_items_in_schema_order() {
        let c = Coll {
            id: "album:x".into(),
            kind: "album",
            title: "A & B".into(),
            artist: Some("Q".into()),
            art: None,
        };
        assert_eq!(
            c.xml(),
            "<mediaCollection><id>album:x</id><itemType>album</itemType><title>A &amp; B</title><artist>Q</artist>\
             <canPlay>true</canPlay><canEnumerate>true</canEnumerate></mediaCollection>"
        );
        assert_eq!(mime(true, "x.flac"), "audio/wav");
        assert_eq!(mime(false, "x.FLAC"), "audio/flac");
    }
}
