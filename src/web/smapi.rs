//! `/smapi`: the Sonos Music API (SOAP), so 441khz shows up as a music service in the
//! Sonos app. Sonos's cloud calls this over public HTTPS; the speakers then fetch audio
//! and covers straight from us on the LAN (`KHZ_SPEAKER_URL`) with signed links.
//!
//! Phase 5 step 1 (the spike): anonymous, acting as the first admin. Menus: Library (was My music),
//! Library (albums → tracks) and Stations (programmed radio from the DJ). Every call is
//! logged, since what Sonos actually sends is half of what the spike is for.

use super::lists::main_collection;
use super::signed::sign;
use super::sonos_queue::Program;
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

pub(super) struct Track {
    id: String,
    pub(super) title: String,
    pub(super) artist: String,
    pub(super) album: String,
    pub(super) seconds: i64,
    pub(super) number: i64,
    pub(super) mime: &'static str,
    pub(super) art: Option<String>,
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

pub(super) struct Ctx<'a> {
    conn: &'a Connection,
    key: &'a [u8],
    speakers: &'a str,
    /// Where covers are fetched from: the phone app loads them, and iOS wants HTTPS, so
    /// the public address Sonos reached us on (through the proxy); else the LAN one.
    images: &'a str,
    library: &'a std::path::Path,
    user: i64,
}

/// Percent-encode each path segment, keeping the slashes.
fn path_enc(s: &str) -> String {
    s.split('/')
        .map(super::library::encode)
        .collect::<Vec<_>>()
        .join("/")
}

impl<'a> Ctx<'a> {
    pub(super) fn new(
        conn: &'a Connection,
        app: &'a Shared,
        speakers: &'a str,
        images: &'a str,
        user: i64,
    ) -> Self {
        Ctx {
            conn,
            key: &app.sign_key,
            speakers,
            images,
            library: &app.cfg.library,
            user,
        }
    }

    pub(super) fn conn(&self) -> &Connection {
        self.conn
    }

    /// The DJ's next song IDs (`None` if no such station or collection).
    pub(super) fn dj_track_ids(
        &self,
        req: &super::stations::DjRequest,
    ) -> anyhow::Result<Option<Vec<String>>> {
        Ok(super::stations::next(self.conn, self.user, req)?.map(|o| {
            o["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i["id"].as_str().map(str::to_string))
                .collect()
        }))
    }

    /// The station or collection's name, as the DJ labels it.
    pub(super) fn dj_label(
        &self,
        req: &super::stations::DjRequest,
    ) -> anyhow::Result<Option<String>> {
        Ok(super::stations::next(self.conn, self.user, req)?
            .and_then(|o| o["label"].as_str().map(str::to_string)))
    }

    fn art(&self, folder: &str) -> String {
        // A month, rounded to a day: stable URLs, so Sonos can cache the images.
        let path = format!("/thumb/{}", path_enc(folder));
        format!(
            "{}{}",
            self.images,
            sign(self.key, &path, 30 * 86_400, 86_400)
        )
    }

    pub(super) fn stream(&self, track: &str) -> String {
        let path = format!("/stream/{}", path_enc(track));
        format!("{}{}", self.speakers, sign(self.key, &path, 86_400, 3_600))
    }

    /// Albums, by artist, within `scope` and optionally one artist or genre.
    fn albums(&self, f: &Filter, index: i64, count: i64) -> anyhow::Result<(i64, Vec<String>)> {
        let (filter, mut args) = f.sql();
        let total: i64 = self.conn.query_row(
            &format!(
                "SELECT count(DISTINCT coalesce(d.release_id, d.folder)) FROM disc d WHERE {filter}"
            ),
            rusqlite::params_from_iter(&args),
            |r| r.get(0),
        )?;
        args.push(count.into());
        args.push(index.into());
        let rows: Vec<(String, String, Option<String>, String, bool)> = self
            .conn
            .prepare(&format!(
                "SELECT coalesce(d.release_id, d.folder) k, coalesce(min(d.album), min(d.folder)), min(d.albumartist),
                        min(d.folder), max(d.cover IS NOT NULL)
                 FROM disc d WHERE {filter} GROUP BY k
                 ORDER BY lower(coalesce(min(d.albumartistsort), min(d.albumartist), '')), min(d.date), k
                 LIMIT ? OFFSET ?"
            ))?
            .query_map(rusqlite::params_from_iter(&args), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        // Albums the collection holds only some tracks of open to just those.
        let picked: std::collections::HashSet<String> = match f.scope {
            Some(c) => self
                .conn
                .prepare("SELECT DISTINCT album_key FROM collection_pick WHERE collection_id = ?")?
                .query_map([c], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
            None => Default::default(),
        };
        let items = rows
            .into_iter()
            .map(|(k, title, artist, folder, cover)| {
                Coll {
                    id: match f.scope {
                        Some(c) if picked.contains(&k) => format!("palbum:{c}:{k}"),
                        _ => format!("album:{k}"),
                    },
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

    /// Album artists (or genres) within a scope, each a container of its albums.
    fn groups(
        &self,
        scope: &str,
        what: &str,
        index: i64,
        count: i64,
    ) -> anyhow::Result<(i64, Vec<String>)> {
        let f = Filter {
            scope: self.scope(scope)?,
            artist: None,
            genre: None,
        };
        let (filter, mut args) = f.sql();
        let (from, name, order) = match what {
            "artist" => (
                "disc d",
                "d.albumartist",
                "lower(coalesce(min(d.albumartistsort), d.albumartist))",
            ),
            _ => (
                "disc d JOIN disc_genre g ON g.folder = d.folder",
                "g.genre",
                "lower(g.genre)",
            ),
        };
        let total: i64 = self.conn.query_row(
            &format!(
                "SELECT count(DISTINCT {name}) FROM {from} WHERE {filter} AND {name} IS NOT NULL"
            ),
            rusqlite::params_from_iter(&args),
            |r| r.get(0),
        )?;
        args.push(count.into());
        args.push(index.into());
        let names: Vec<String> = self
            .conn
            .prepare(&format!(
                "SELECT {name} FROM {from} WHERE {filter} AND {name} IS NOT NULL
                 GROUP BY {name} ORDER BY {order} LIMIT ? OFFSET ?"
            ))?
            .query_map(rusqlite::params_from_iter(&args), |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let items = names
            .into_iter()
            .map(|n| {
                let kind = if what == "artist" { "artist" } else { "genre" };
                Coll {
                    id: format!("{what}:{scope}:{n}"),
                    kind,
                    title: n,
                    artist: None,
                    art: None,
                }
                .xml()
            })
            .collect();
        Ok((total, items))
    }

    /// `mine`, `lib` or `c<collection id>` → which collection (None = the whole library).
    fn scope(&self, s: &str) -> anyhow::Result<Option<i64>> {
        Ok(match s {
            "mine" => Some(main_collection(self.conn, self.user)?.unwrap_or(-1)),
            "lib" => None,
            c => Some(
                c.strip_prefix('c')
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(-1),
            ),
        })
    }

    fn track_rows(&self, sql_where: &str, args: &[&str]) -> anyhow::Result<Vec<Track>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT t.id, coalesce(t.title, ''), coalesce(nullif(t.artist, ''), d.albumartist, ''),
                        coalesce(d.album, d.folder), d.folder, d.cover IS NOT NULL,
                        coalesce(t.samples, 0) / coalesce(t.sample_rate, 44100), t.position,
                        t.start_sample IS NOT NULL, t.file
                 FROM track t JOIN disc d ON d.folder = t.folder {sql_where}"
            ))?
            .query_map(rusqlite::params_from_iter(args), |r| {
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
            &[key],
        )
    }

    /// `<collection>:<album key>`: the tracks of the album that collection holds (it holds
    /// only some: `palbum:` containers).
    fn picked_tracks(&self, rest: &str) -> anyhow::Result<Vec<Track>> {
        let Some((coll, key)) = rest.split_once(':') else {
            return Ok(Vec::new());
        };
        self.track_rows(
            "WHERE t.id IN (SELECT track_id FROM collection_track WHERE collection_id = CAST(?1 AS INTEGER) AND album_key = ?2)
             ORDER BY d.medium, d.folder, t.position, t.segment",
            &[coll, key],
        )
    }

    pub(super) fn track(&self, id: &str) -> anyhow::Result<Option<Track>> {
        Ok(self.track_rows("WHERE t.id = ?", &[id])?.pop())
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
                    id: Program::Station(id).id(),
                    kind: "program",
                    title: name,
                    artist: None,
                    art: None,
                }
                .xml()
            })
            .collect())
    }

    fn collections(&self) -> anyhow::Result<Vec<String>> {
        Ok(self
            .conn
            .prepare(
                "SELECT id, name FROM collection
                 ORDER BY CASE WHEN owner = ?1 THEN 0 WHEN owner IS NULL THEN 1 ELSE 2 END, main DESC, lower(name)",
            )?
            .query_map([self.user], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(id, name)| menu(&format!("coll:{id}"), &name).xml())
            .collect())
    }

    /// Every playlist: yours first.
    fn playlists(&self) -> anyhow::Result<Vec<(String, String)>> {
        let me: String =
            self.conn
                .query_row("SELECT name FROM user WHERE id = ?", [self.user], |r| {
                    r.get(0)
                })?;
        let mut all = Vec::new();
        for owner in crate::playlist::owners(self.library)? {
            for name in crate::playlist::list(self.library, &owner)? {
                all.push((owner.clone(), name));
            }
        }
        all.sort_by_key(|(o, n)| (*o != me, o.to_lowercase(), n.to_lowercase()));
        Ok(all)
    }

    fn playlist_tracks(&self, owner: &str, name: &str) -> anyhow::Result<Vec<Track>> {
        let mut out = Vec::new();
        for e in crate::playlist::read(self.library, owner, name)? {
            if let Some(item) = super::lists::resolve(self.conn, &e)?
                && let Some(t) = self.track(&item.id)?
            {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// The DJ's next songs for a station or one collection.
    fn dj_tracks(&self, req: &super::stations::DjRequest) -> anyhow::Result<Option<Vec<Track>>> {
        let Some(out) = super::stations::next(self.conn, self.user, req)? else {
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
        let paged = |(total, items): (i64, Vec<String>)| list(index, total, &items);
        let browse = |scope: &str| {
            vec![
                menu(&format!("albums:{scope}"), "Albums").xml(),
                menu(&format!("artists:{scope}"), "Artists").xml(),
                menu(&format!("genres:{scope}"), "Genres").xml(),
            ]
        };
        let (kind, rest) = id.split_once(':').unwrap_or((id, ""));
        let dj = |req: super::stations::DjRequest| -> anyhow::Result<Option<String>> {
            Ok(self.dj_tracks(&req)?.map(|t| {
                let items: Vec<String> = t.iter().map(Track::xml).collect();
                list(0, items.len() as i64, &items)
            }))
        };
        Ok(Some(match kind {
            "root" => page(vec![
                menu("mine", "Library").xml(),
                menu("stations", "Stations").xml(),
                menu("colls", "Collections").xml(),
                menu("playlists", "Playlists").xml(),
                menu("library", "Catalog").xml(),
            ]),
            "mine" => page(browse("mine")),
            "library" => page(browse("lib")),
            "stations" => page(self.stations()?),
            "colls" => page(self.collections()?),
            "playlists" => page(
                self.playlists()?
                    .into_iter()
                    .map(|(o, n)| {
                        Coll {
                            id: format!("pl:{o}/{n}"),
                            kind: "playlist",
                            title: n,
                            artist: Some(o),
                            art: None,
                        }
                        .xml()
                    })
                    .collect(),
            ),
            "coll" => {
                let mut items = vec![
                    Coll {
                        id: rest.parse().map_or_else(
                            |_| format!("cdj:{rest}"),
                            |c| Program::Collection(c).id(),
                        ),
                        kind: "program",
                        title: "DJ".into(),
                        artist: None,
                        art: None,
                    }
                    .xml(),
                ];
                items.extend(browse(&format!("c{rest}")));
                page(items)
            }
            "albums" => paged(self.albums(
                &Filter {
                    scope: self.scope(rest)?,
                    artist: None,
                    genre: None,
                },
                index,
                count,
            )?),
            "artists" => paged(self.groups(rest, "artist", index, count)?),
            "genres" => paged(self.groups(rest, "genre", index, count)?),
            "artist" | "genre" => {
                let Some((scope, name)) = rest.split_once(':') else {
                    return Ok(None);
                };
                let f = Filter {
                    scope: self.scope(scope)?,
                    artist: (kind == "artist").then(|| name.to_string()),
                    genre: (kind == "genre").then(|| name.to_string()),
                };
                paged(self.albums(&f, index, count)?)
            }
            "album" => page(self.album_tracks(rest)?.iter().map(Track::xml).collect()),
            "palbum" => page(self.picked_tracks(rest)?.iter().map(Track::xml).collect()),
            "pl" => {
                let Some((owner, name)) = rest.split_once('/') else {
                    return Ok(None);
                };
                page(
                    self.playlist_tracks(owner, name)?
                        .iter()
                        .map(Track::xml)
                        .collect(),
                )
            }
            "station" | "smapicontainer" | "cdj" => {
                // Programs: a speaker without the cloud queue asks for a batch here.
                let Some(p) = Program::parse(id) else {
                    return Ok(None);
                };
                if let Program::List(n) = p {
                    let Some(l) = super::sonos_queue::sent_list(self.conn, n)? else {
                        return Ok(None);
                    };
                    let (from, count) = (index.max(0) as usize, count.max(0) as usize);
                    let mut out = Vec::new();
                    for t in l.tracks.iter().skip(from).take(count) {
                        out.extend(self.track(t)?.map(|t| t.xml()));
                    }
                    return Ok(Some(list(index, l.tracks.len() as i64, &out)));
                }
                return match p.dj(DJ_BATCH, Vec::new()) {
                    Some(req) => dj(req),
                    None => Ok(None),
                };
            }
            _ => return Ok(None),
        }))
    }

    /// Any browsable thing by ID, for metadata requests about containers (the current
    /// Sonos app asks getMediaMetadata about albums and menus too).
    fn collection(&self, id: &str) -> anyhow::Result<Option<Coll>> {
        let named = |sql: &str, key: &str| -> anyhow::Result<Option<String>> {
            Ok(self.conn.query_row(sql, [key], |r| r.get(0)).optional()?)
        };
        let (kind, rest) = id.split_once(':').unwrap_or((id, ""));
        let m = |t: &str| Some(menu(id, t));
        Ok(match kind {
            "root" => m("441khz"),
            "mine" => m("Library"),
            "library" => m("Catalog"),
            "stations" => m("Stations"),
            "colls" => m("Collections"),
            "playlists" => m("Playlists"),
            "albums" => m("Albums"),
            "artists" => m("Artists"),
            "genres" => m("Genres"),
            "artist" | "genre" => rest.split_once(':').map(|(_, n)| Coll {
                id: id.into(),
                kind: if kind == "artist" { "artist" } else { "genre" },
                title: n.into(),
                artist: None,
                art: None,
            }),
            "coll" => named("SELECT name FROM collection WHERE id = ?", rest)?.map(|n| menu(id, &n)),
            "station" | "smapicontainer" | "cdj" => match Program::parse(id) {
                Some(Program::Station(n)) => named("SELECT name FROM station WHERE id = ?", &n.to_string())?
                    .map(|t| Coll { id: id.into(), kind: "program", title: t, artist: None, art: None }),
                Some(Program::Collection(n)) => named("SELECT name FROM collection WHERE id = ?", &n.to_string())?
                    .map(|t| Coll { id: id.into(), kind: "program", title: format!("DJ: {t}"), artist: None, art: None }),
                Some(Program::List(n)) => super::sonos_queue::sent_list(self.conn, n)?
                    .map(|l| Coll { id: id.into(), kind: "program", title: l.title, artist: None, art: None }),
                None => None,
            },
            "pl" => rest.split_once('/').map(|(o, n)| Coll {
                id: id.into(),
                kind: "playlist",
                title: n.into(),
                artist: Some(o.into()),
                art: None,
            }),
            "album" | "palbum" => self
                .conn
                .query_row(
                    "SELECT coalesce(min(album), min(folder)), min(albumartist), min(folder), max(cover IS NOT NULL)
                     FROM disc WHERE coalesce(release_id, folder) = ? HAVING count(*) > 0",
                    [if kind == "palbum" { rest.split_once(':').map_or(rest, |(_, k)| k) } else { rest }],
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
            _ => None,
        })
    }

    /// Changes whenever browsing could look different, so Sonos refreshes its cache. Bump the
    /// `v` prefix when the shape of what we return changes.
    fn catalog_version(&self) -> anyhow::Result<String> {
        Ok(self.conn.query_row(
            "SELECT 'v5-' || (SELECT count(*) FROM track) || '-' || coalesce((SELECT max(scanned_at) FROM disc), '') || '-' ||
                    (SELECT count(*) FROM collection_album) || '-' || (SELECT count(*) FROM collection_pick) || '-' ||
                    (SELECT count(*) FROM collection) || '-' ||
                    (SELECT count(*) FROM station)",
            [],
            |r| r.get(0),
        )?)
    }
}

/// How many songs a station hands Sonos at a time; it asks again when it runs low.
const DJ_BATCH: usize = 50;

fn menu(id: &str, title: &str) -> Coll {
    Coll {
        id: id.into(),
        kind: "container",
        title: title.into(),
        artist: None,
        art: None,
    }
}

/// Which albums: a collection (or the whole library), maybe one artist or genre.
struct Filter {
    scope: Option<i64>,
    artist: Option<String>,
    genre: Option<String>,
}

impl Filter {
    /// SQL over `disc d` and its arguments.
    fn sql(&self) -> (String, Vec<rusqlite::types::Value>) {
        let mut parts = vec!["1".to_string()];
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(c) = self.scope {
            parts.push(
                "coalesce(d.release_id, d.folder) IN (SELECT album_key FROM collection_album WHERE collection_id = ?)".into(),
            );
            args.push(c.into());
        }
        if let Some(a) = &self.artist {
            parts.push("d.albumartist = ?".into());
            args.push(a.clone().into());
        }
        if let Some(g) = &self.genre {
            parts.push("d.folder IN (SELECT folder FROM disc_genre WHERE genre = ?)".into());
            args.push(g.clone().into());
        }
        (parts.join(" AND "), args)
    }
}

/// `https://<host>` when the request came through an HTTPS proxy.
pub(super) fn public_base(headers: &HeaderMap) -> Option<String> {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
    let proto = get("x-forwarded-proto")?;
    let host = get("x-forwarded-host").or_else(|| get("host"))?;
    let ok = |c: char| c.is_ascii_alphanumeric() || ".-:[]".contains(c);
    (proto == "https" && !host.is_empty() && host.chars().all(ok))
        .then(|| format!("https://{host}{}", super::forwarded_prefix(headers)))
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

/// Before anyone has linked an account, requests act as the first admin (the anonymous
/// spike setup). Once someone links, every request needs a token.
pub(super) fn anonymous_user(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM sonos_link) THEN NULL ELSE (SELECT min(id) FROM user WHERE admin = 1) END",
        [],
        |r| r.get(0),
    )
}

pub fn token_hash(token: &str) -> String {
    use sha1::{Digest, Sha1};
    Sha1::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The user a token belongs to (and note that it was used).
pub(super) fn token_user(conn: &Connection, token: &str) -> rusqlite::Result<Option<i64>> {
    let hash = token_hash(token);
    let user = conn
        .query_row(
            "SELECT user_id FROM sonos_link WHERE token_hash = ?",
            [&hash],
            |r| r.get(0),
        )
        .optional()?;
    if user.is_some() {
        conn.execute(
            "UPDATE sonos_link SET last_used = datetime('now')
             WHERE token_hash = ? AND (last_used IS NULL OR last_used < datetime('now', '-5 minutes'))",
            [&hash],
        )?;
    }
    Ok(user)
}

/// A fault Sonos acts on: `detail` carries ExceptionInfo / SonosError.
fn fault_detail(code: &str, text: &str, sonos_error: u32) -> Response {
    eprintln!("smapi fault {code}: {text}");
    envelope(
        format!(
            "<s:Fault><faultcode>s:{code}</faultcode><faultstring>{t}</faultstring><detail>\
             <ExceptionInfo>{t}</ExceptionInfo><SonosError>{sonos_error}</SonosError></detail></s:Fault>",
            t = esc(text)
        ),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
}

const LINK_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789"; // no 0/O, 1/I

/// `getAppLink`: a fresh link code and the page (on our side) where you confirm it.
fn app_link(conn: &Connection, household: &str, base: &str) -> anyhow::Result<String> {
    conn.execute(
        "DELETE FROM sonos_link_code WHERE created_at < datetime('now', '-1 hour')",
        [],
    )?;
    let raw = super::random_token()?;
    let code: String = raw
        .as_bytes()
        .chunks(2)
        .take(8)
        .map(|b| {
            LINK_ALPHABET[(u8::from_str_radix(std::str::from_utf8(b).unwrap_or("0"), 16)
                .unwrap_or(0)
                % 32) as usize] as char
        })
        .collect();
    let device = super::random_token()?;
    conn.execute(
        "INSERT INTO sonos_link_code (code, device, household) VALUES (?, ?, ?)",
        params![code, device, household],
    )?;
    let url = format!("{base}/sonos/link?code={code}");
    Ok(format!(
        "<getAppLinkResult><authorizeAccount><appUrl>{0}</appUrl><appUrlStringId>SIGN_IN</appUrlStringId><deviceLink>\
         <regUrl>{0}</regUrl><linkCode>{code}</linkCode><showLinkCode>true</showLinkCode>\
         <linkDeviceId>{device}</linkDeviceId></deviceLink></authorizeAccount></getAppLinkResult>",
        esc(&url)
    ))
}

enum Linked {
    Token(String),
    Waiting,
    Failed,
}

/// `getDeviceAuthToken`: once the code is confirmed, issue the account's token (once).
/// The token starts with this server's gateway ID when it's on the gateway, so the
/// gateway can send everything Sonos asks with it here (one Sonos integration for every
/// server).
fn device_token(
    conn: &Connection,
    household: &str,
    code: &str,
    device: &str,
    home: Option<&str>,
) -> anyhow::Result<Linked> {
    let row: Option<(String, String, Option<i64>)> = conn
        .query_row(
            "SELECT device, household, user_id FROM sonos_link_code
             WHERE code = ? AND created_at >= datetime('now', '-1 hour')",
            [code],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((want_device, want_household, user)) = row else {
        return Ok(Linked::Failed);
    };
    if want_household != household || (!device.is_empty() && want_device != device) {
        return Ok(Linked::Failed);
    }
    let Some(user) = user else {
        return Ok(Linked::Waiting);
    };
    let token = match home {
        Some(h) => format!("{h}.{}", super::random_token()?),
        None => super::random_token()?,
    };
    conn.execute(
        "INSERT INTO sonos_link (token_hash, user_id, household) VALUES (?, ?, ?)",
        params![token_hash(&token), user, household],
    )?;
    conn.execute("DELETE FROM sonos_link_code WHERE code = ?", [code])?;
    Ok(Linked::Token(token))
}

fn token_result(conn: &Connection, user: i64, token: &str) -> rusqlite::Result<String> {
    let name: String =
        conn.query_row("SELECT name FROM user WHERE id = ?", [user], |r| r.get(0))?;
    Ok(format!(
        "<authToken>{}</authToken><privateKey>441khz</privateKey><userInfo><userIdHashCode>{}</userIdHashCode>\
         <nickname>{}</nickname></userInfo>",
        esc(token),
        &token_hash(&format!("441khz-user-{user}"))[..16],
        esc(&name.chars().take(32).collect::<String>())
    ))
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
    // The account token: in the SOAP credentials, or as an OAuth bearer.
    let token = field(&body, "token").filter(|t| !t.is_empty()).or_else(|| {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|t| t.trim().to_string())
    });
    let extra = [
        "seconds",
        "status",
        "offsetMillis",
        "contextId",
        "action",
        "householdId",
        "linkCode",
    ]
    .iter()
    .filter_map(|f| field(&body, f).map(|v| format!(" {f}={v}")))
    .collect::<String>();
    eprintln!(
        "smapi {m} id={id:?} index={index} count={count}{extra} token={} device={:?} ua={ua:?}",
        if token.is_some() { "yes" } else { "no" },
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
        let household = field(&body, "householdId").unwrap_or_default();
        // Linking needs no account yet.
        match m.as_str() {
            "getAppLink" => {
                let x = app_link(&conn, &household, &images)?;
                return Ok(reply(&m, &x));
            }
            "getDeviceAuthToken" => {
                let code = field(&body, "linkCode").unwrap_or_default();
                let device = field(&body, "linkDeviceId").unwrap_or_default();
                let home = super::gateway::server_id();
                return Ok(match device_token(&conn, &household, &code, &device, home)? {
                    Linked::Token(t) => {
                        let user = token_user(&conn, &t)?.unwrap_or(0);
                        let x = token_result(&conn, user, &t)?;
                        reply(&m, &format!("<getDeviceAuthTokenResult>{x}</getDeviceAuthTokenResult>"))
                    }
                    Linked::Waiting => fault_detail("Client.NOT_LINKED_RETRY", "Retry token request.", 5),
                    Linked::Failed => fault_detail("Client.NOT_LINKED_FAILURE", "Restart authentication.", 6),
                });
            }
            "reportAccountAction" => return Ok(reply(&m, "")),
            _ => {}
        }
        let user = match &token {
            Some(t) => token_user(&conn, t)?,
            None => anonymous_user(&conn)?,
        };
        let Some(user) = user else {
            // A revoked or unknown token asks you to sign in again where Sonos allows it.
            let code = match (&token, m.as_str()) {
                (Some(_), "getMetadata" | "getMediaURI") => "Client.AuthTokenExpired",
                _ => "Client.LoginUnauthorized",
            };
            return Ok(fault(code, "sign in to 441khz again"));
        };
        let cx = Ctx {
            conn: &conn,
            key: &app.sign_key,
            speakers: &speakers,
            images: &images,
            library: &app.cfg.library,
            user,
        };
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
                Some(t) => reply(&m, &format!("<getMediaURIResult>{}</getMediaURIResult>", esc(&cx.stream(&t.id)))),
                None => fault("Client.ItemNotFound", &format!("no such track: {id}")),
            },
            "getLastUpdate" => reply(
                &m,
                &format!(
                    "<getLastUpdateResult><catalog>{}</catalog><favorites>0</favorites><pollInterval>300</pollInterval></getLastUpdateResult>",
                    esc(&cx.catalog_version()?)
                ),
            ),
            // Tokens don't expire; a refresh hands back the same one.
            "refreshAuthToken" => match &token {
                Some(t) => reply(&m, &format!("<refreshAuthTokenResult>{}</refreshAuthTokenResult>", token_result(&conn, user, t)?)),
                None => fault("Client.LoginUnauthorized", "no token to refresh"),
            },
            // Play reports: logged above; turned into listening events in step 3.
            "reportPlaySeconds" => reply(&m, "<reportPlaySecondsResult><interval>30</interval></reportPlaySecondsResult>"),
            "reportPlayStatus" | "setPlayedSeconds" => reply(&m, ""),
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

    #[test]
    fn a_collection_with_picked_tracks_opens_to_just_those() {
        let dir = std::env::temp_dir().join(format!("khz-smapi-picks-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('u', 'x');
             INSERT INTO collection (id, name, owner) VALUES (5, 'C', 1);
             INSERT INTO disc (folder, media, release_id, medium, album, fingerprint) VALUES
               ('a', 'cd', 'R', 1, 'Picked', ''), ('x', 'cd', NULL, 1, 'Whole', '');
             INSERT INTO track (id, folder, position, file, tags) VALUES
               ('a/01', 'a', 1, 'a/01.flac', '{}'), ('a/02', 'a', 2, 'a/02.flac', '{}'),
               ('x/01', 'x', 1, 'x/01.flac', '{}');
             INSERT INTO collection_album (collection_id, album_key) VALUES (5, 'R'), (5, 'x');
             INSERT INTO collection_pick VALUES (5, 'R', 'a/02');",
        )
        .unwrap();
        let ctx = Ctx {
            conn: &conn,
            key: b"k",
            speakers: "http://s",
            images: "http://s",
            library: std::path::Path::new("/nonexistent"),
            user: 1,
        };
        let albums = ctx.get_metadata("albums:c5", 0, 100).unwrap().unwrap();
        assert!(albums.contains("<id>palbum:5:R</id>"), "{albums}");
        assert!(albums.contains("<id>album:x</id>"), "{albums}");
        let picked = ctx.get_metadata("palbum:5:R", 0, 100).unwrap().unwrap();
        assert!(
            picked.contains("a/02") && !picked.contains("a/01"),
            "{picked}"
        );
        // The whole catalog still lists it as a plain album, all tracks.
        let lib = ctx.get_metadata("albums:lib", 0, 100).unwrap().unwrap();
        assert!(lib.contains("<id>album:R</id>"), "{lib}");
        let whole = ctx.get_metadata("album:R", 0, 100).unwrap().unwrap();
        assert!(whole.contains("a/01") && whole.contains("a/02"), "{whole}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
