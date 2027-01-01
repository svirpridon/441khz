//! `/speakers` (the "Sonos" tab): the Sonos speakers on the LAN in their groups, each
//! with its model's icon; drag one onto another to group them, ✕ to take one out. The
//! selected group's pane: what it plays, play/pause, skip, volume, start a station or a
//! collection's DJ, add a speaker, and, when it plays one of ours, its upcoming songs
//! (from the cloud queue, sonos_queue.rs) to remove or reorder. A queue change bumps its
//! version; the speaker checks that as each song ends, so it takes effect from the next
//! song.

use super::auth::User;
use super::sonos_queue::{Program, item_number};
use super::{AppError, Shared};
use crate::upnp::{self, Account, Group, NowPlaying};
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Rooms change rarely; look again after this long (or when a speaker stops answering).
const TOPOLOGY_TTL: Duration = Duration::from_secs(120);
const UPCOMING_SHOWN: usize = 15;

struct Cache {
    at: Instant,
    groups: Vec<Group>,
}

static ROOMS: Mutex<Option<Cache>> = Mutex::new(None);

/// What each speaker is (by UUID), read once from its device description, and its
/// icon's bytes once fetched. Models don't change while we run.
static DEVICES: Mutex<Option<HashMap<String, upnp::Device>>> = Mutex::new(None);
static ICONS: Mutex<Option<HashMap<String, Vec<u8>>>> = Mutex::new(None);

/// The models of these speakers, asking the ones not known yet (all at once).
fn devices(members: &[&upnp::Member]) -> HashMap<String, upnp::Device> {
    let known = DEVICES.lock().unwrap().clone().unwrap_or_default();
    let missing: Vec<&&upnp::Member> = members
        .iter()
        .filter(|m| !known.contains_key(&m.uuid))
        .collect();
    let found: Vec<(String, upnp::Device)> = std::thread::scope(|s| {
        let hs: Vec<_> = missing
            .iter()
            .map(|m| s.spawn(|| upnp::describe(&m.ip).ok().map(|d| (m.uuid.clone(), d))))
            .collect();
        hs.into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    let mut all = DEVICES.lock().unwrap();
    let map = all.get_or_insert_with(HashMap::new);
    map.extend(found);
    map.clone()
}

/// The rooms, from the cache or the network.
/// The groups: from the speakers' events when we have them (sonos_live), else asked.
fn groups(fresh: bool) -> Vec<Group> {
    super::sonos_live::groups().unwrap_or_else(|| polled(fresh))
}

/// The groups, asked of the speakers (the cached answer unless `fresh`).
pub(super) fn discover() -> Vec<Group> {
    polled(true)
}

fn polled(fresh: bool) -> Vec<Group> {
    if !fresh
        && let Some(c) = ROOMS.lock().unwrap().as_ref()
        && c.at.elapsed() < TOPOLOGY_TTL
    {
        return c.groups.clone();
    }
    // Every speaker we know, else whoever answers a search.
    let known: Vec<String> = ROOMS
        .lock()
        .unwrap()
        .as_ref()
        .map(|c| {
            c.groups
                .iter()
                .flat_map(|g| g.members.iter().map(|m| m.ip.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut best = fullest(&known);
    if best.is_empty() {
        best = fullest(&upnp::search(Duration::from_millis(1500)));
    }
    if !best.is_empty() {
        *ROOMS.lock().unwrap() = Some(Cache {
            at: Instant::now(),
            groups: best.clone(),
        });
    }
    best
}

/// Ask these speakers (all at once) for the household's groups and keep the fullest
/// answer: some older speakers hold a stale view that leaves rooms out.
fn fullest(ips: &[String]) -> Vec<Group> {
    let views: Vec<Vec<Group>> = std::thread::scope(|s| {
        let hs: Vec<_> = ips
            .iter()
            .take(32)
            .map(|ip| s.spawn(move || upnp::topology(ip).ok()))
            .collect();
        hs.into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    pick_fullest(views)
}

/// The view with the most speakers (the first such, when several tie).
pub(super) fn pick_fullest(views: Vec<Vec<Group>>) -> Vec<Group> {
    let count = |v: &Vec<Group>| v.iter().map(|g| g.members.len()).sum::<usize>();
    let mut best: Option<Vec<Group>> = None;
    for v in views {
        if best.as_ref().is_none_or(|b| count(&v) > count(b)) {
            best = Some(v);
        }
    }
    best.unwrap_or_default()
}

#[derive(Serialize)]
struct Upcoming {
    item: i64,
    title: String,
    artist: String,
    /// The next song: the speaker has it already.
    locked: bool,
}

#[derive(Serialize)]
struct Speaker {
    uuid: String,
    name: String,
    model: String,
    icon: bool,
}

#[derive(Serialize)]
struct Room {
    id: String,
    name: String,
    members: Vec<Speaker>,
    now: Option<NowPlaying>,
    /// `1:02 / 4:19`.
    clock: Option<String>,
    playing: bool,
    /// The station or DJ, when the room plays one of ours.
    program: Option<String>,
    program_owner: Option<String>,
    upcoming: Vec<Upcoming>,
    error: Option<String>,
}

#[derive(Serialize)]
struct Choice {
    id: String,
    name: String,
}

/// `x-sonosapi-radio:smapicontainer%3a1?…` → the program.
fn program_of(uri: &str) -> Option<Program> {
    let id = uri
        .strip_prefix("x-sonosapi-radio:")?
        .split('?')
        .next()?
        .replace("%3a", ":")
        .replace("%3A", ":");
    Program::parse(&id).filter(|_| id.starts_with("smapicontainer:"))
}

fn program_name(conn: &Connection, p: Program) -> anyhow::Result<Option<String>> {
    Ok(match p {
        Program::Station(n) => conn
            .query_row("SELECT name FROM station WHERE id = ?", [n], |r| r.get(0))
            .optional()?,
        Program::Collection(n) => conn
            .query_row("SELECT name FROM collection WHERE id = ?", [n], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .map(|n| format!("DJ: {n}")),
        Program::List(n) => super::sonos_queue::sent_list(conn, n)?.map(|l| l.title),
    })
}

/// Start a program in a room on this user's Sonos account; its name.
fn start(conn: &Connection, user: i64, ip: &str, p: Program) -> anyhow::Result<String> {
    let Some(acct) = account(conn, user)? else {
        anyhow::bail!("{NOT_LINKED}");
    };
    let name = program_name(conn, p)?.unwrap_or_else(|| "441khz".into());
    upnp::start_program(ip, &acct, &p.id(), &name)?;
    Ok(name)
}

const NOT_LINKED: &str = "441khz hasn't seen your Sonos account play yet. Play anything from 441khz in the Sonos app once, open the Sonos page while it plays, then try again.";

/// `GET /api/speakers`: the groups a Play button can send to, for its menu.
pub async fn targets(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    tokio::task::spawn_blocking(move || {
        let linked = account(&app.db()?, user.id)?.is_some();
        let list: Vec<serde_json::Value> = groups(false)
            .iter()
            .map(|g| {
                let now = super::sonos_live::now(&g.coordinator.uuid);
                let playing = now
                    .filter(|n| n.state == "PLAYING" || n.state == "TRANSITIONING")
                    .map(|n| n.title);
                serde_json::json!({ "id": g.coordinator.uuid, "name": g.name(), "playing": playing })
            })
            .collect();
        Ok(axum::Json(serde_json::json!({
            "groups": list,
            "problem": (!linked).then_some(NOT_LINKED),
        }))
        .into_response())
    })
    .await?
}

/// What a Play button sends to a group: a station, a collection's DJ, or these tracks.
#[derive(Deserialize)]
pub struct PlayHere {
    station: Option<i64>,
    collection: Option<i64>,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    context: String,
}

/// `POST /api/speakers/<group>/play`: play it there. `{message}`, with 409 when it didn't.
pub async fn send(
    State(app): State<Shared>,
    user: User,
    Path(room): Path<String>,
    axum::Json(s): axum::Json<PlayHere>,
) -> Result<Response, AppError> {
    tokio::task::spawn_blocking(move || {
        let conn = app.db()?;
        let done: anyhow::Result<String> = (|| {
            // The group may have changed since the menu opened: any of its speakers will do.
            let Some(g) = groups(false)
                .into_iter()
                .find(|g| g.members.iter().any(|m| m.uuid == room))
            else {
                anyhow::bail!("That speaker isn't there any more.");
            };
            let p = match (s.station, s.collection) {
                (Some(n), _) => Program::Station(n),
                (_, Some(n)) => Program::Collection(n),
                _ if s.ids.is_empty() => anyhow::bail!("Nothing to play."),
                _ => super::sonos_queue::send_list(
                    &conn,
                    user.id,
                    &super::sonos_queue::SentList {
                        title: if s.title.trim().is_empty() {
                            "441khz".into()
                        } else {
                            s.title.trim().to_string()
                        },
                        context: s.context.clone(),
                        tracks: s.ids.clone(),
                    },
                )?,
            };
            let name = start(&conn, user.id, &g.coordinator.ip, p)
                .map_err(|e| anyhow::anyhow!("{} didn't start: {e:#}", g.name()))?;
            Ok(format!("Playing {name} in {}.", g.name()))
        })();
        Ok(match done {
            Ok(m) => axum::Json(serde_json::json!({ "message": m })).into_response(),
            Err(e) => (
                axum::http::StatusCode::CONFLICT,
                axum::Json(serde_json::json!({ "message": format!("{e:#}") })),
            )
                .into_response(),
        })
    })
    .await?
}

/// Speakers playing from 441khz say which account they use; remember its serial number
/// so the web can start programs on that account.
fn learn_account(conn: &Connection, now: &NowPlaying) -> rusqlite::Result<()> {
    let (Some((sid, serial)), Some(key)) = (
        upnp::uri_account(&now.source_uri),
        upnp::desc_account(&now.source_account),
    ) else {
        return Ok(());
    };
    conn.execute(
        "UPDATE sonos_link SET sid = ?1, serial = ?2
         WHERE substr(household, -length(?3) - 1) = '_' || ?3 AND (sid IS NOT ?1 OR serial IS NOT ?2)",
        params![sid, serial, key],
    )?;
    Ok(())
}

/// This user's account as Sonos knows it, if we've seen it play.
fn account(conn: &Connection, user: i64) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        "SELECT sid, serial, household FROM sonos_link
         WHERE user_id = ? AND sid IS NOT NULL AND serial IS NOT NULL
         ORDER BY last_used DESC LIMIT 1",
        [user],
        |r| {
            let household: String = r.get(2)?;
            Ok(Account {
                sid: r.get(0)?,
                serial: r.get(1)?,
                key: household.rsplit('_').next().unwrap_or("").to_string(),
            })
        },
    )
    .optional()
}

/// The queue holding item `playing` (what the room plays now): its id, owner, and the
/// position of that item.
fn queue_of(conn: &Connection, playing: i64) -> rusqlite::Result<Option<(i64, String, i64)>> {
    conn.query_row(
        "SELECT q.id, u.name, i.pos FROM sonos_queue_item i
           JOIN sonos_queue q ON q.id = i.queue_id JOIN user u ON u.id = q.user_id
         WHERE i.id = ?",
        [playing],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
}

/// What follows `playing`. The first one is already on its way to the speaker (it picks
/// its next song before it checks for changes), so it's locked.
fn upcoming(conn: &Connection, playing: i64) -> rusqlite::Result<(Option<String>, Vec<Upcoming>)> {
    let Some((queue, owner, pos)) = queue_of(conn, playing)? else {
        return Ok((None, Vec::new()));
    };
    let mut list: Vec<Upcoming> = conn
        .prepare(
            "SELECT i.id, coalesce(t.title, ''), coalesce(t.artist, '')
             FROM sonos_queue_item i LEFT JOIN track t ON t.id = i.track_id
             WHERE i.queue_id = ?1 AND i.pos > ?2
             ORDER BY i.pos, i.id LIMIT ?3",
        )?
        .query_map(params![queue, pos, UPCOMING_SHOWN as i64], |r| {
            Ok(Upcoming {
                item: r.get(0)?,
                title: r.get(1)?,
                artist: r.get(2)?,
                locked: false,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(first) = list.first_mut() {
        first.locked = true;
    }
    Ok((Some(owner), list))
}

fn rooms(conn: &Connection, fresh: bool) -> anyhow::Result<Vec<Room>> {
    let groups = groups(fresh);
    let models = devices(
        &groups
            .iter()
            .flat_map(|g| g.members.iter())
            .collect::<Vec<_>>(),
    );
    // What each room plays: from its events, else ask it (all at once: a few HTTP calls
    // each on the LAN).
    let states: Vec<anyhow::Result<NowPlaying>> = std::thread::scope(|s| {
        let handles: Vec<_> = groups
            .iter()
            .map(|g| {
                s.spawn(|| match super::sonos_live::now(&g.coordinator.uuid) {
                    Some(n) if !n.state.is_empty() => Ok(n),
                    _ => upnp::now_playing(&g.coordinator.ip),
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("panicked")))
            })
            .collect()
    });
    let mut out = Vec::new();
    for (g, st) in groups.iter().zip(states) {
        let mut room = Room {
            id: g.coordinator.uuid.clone(),
            name: g.name(),
            members: g
                .members
                .iter()
                .map(|m| {
                    let d = models.get(&m.uuid);
                    Speaker {
                        uuid: m.uuid.clone(),
                        name: m.name.clone(),
                        model: d.map(|d| d.model.clone()).unwrap_or_default(),
                        icon: d.is_some_and(|d| d.icon.is_some()),
                    }
                })
                .collect(),
            now: None,
            clock: None,
            playing: false,
            program: None,
            program_owner: None,
            upcoming: Vec::new(),
            error: None,
        };
        match st {
            Ok(now) => {
                learn_account(conn, &now)?;
                room.playing = now.state == "PLAYING" || now.state == "TRANSITIONING";
                if let Some(p) = program_of(&now.source_uri) {
                    room.program = program_name(conn, p)?;
                    if let Some(n) = now.item.as_deref().and_then(item_number) {
                        let (owner, list) = upcoming(conn, n)?;
                        room.program_owner = owner;
                        room.upcoming = list;
                    }
                }
                if now.duration > 0 {
                    let c = |s: u32| format!("{}:{:02}", s / 60, s % 60);
                    room.clock = Some(format!("{} / {}", c(now.position), c(now.duration)));
                }
                room.now = Some(now);
            }
            Err(e) => room.error = Some(format!("{e:#}")),
        }
        out.push(room);
    }
    Ok(out)
}

fn choices(conn: &Connection, user: i64) -> rusqlite::Result<Vec<Choice>> {
    let mut v: Vec<Choice> = conn
        .prepare("SELECT id, name FROM station ORDER BY owner != ?, lower(name)")?
        .query_map([user], |r| {
            Ok(Choice {
                id: Program::Station(r.get(0)?).id(),
                name: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    v.extend(
        conn.prepare(
            "SELECT id, name FROM collection
             ORDER BY CASE WHEN owner = ?1 THEN 0 WHEN owner IS NULL THEN 1 ELSE 2 END, main DESC, lower(name)",
        )?
        .query_map([user], |r| {
            Ok(Choice {
                id: Program::Collection(r.get(0)?).id(),
                name: format!("DJ: {}", r.get::<_, String>(1)?),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    Ok(v)
}

fn render(
    app: &Shared,
    user: &User,
    selected: Option<&str>,
    fresh: bool,
    msg: Option<String>,
    err: Option<String>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let rooms = rooms(&conn, fresh || err.is_some())?;
    // The group asked for (by any of its speakers), else the first playing, else the first.
    let sel = selected
        .and_then(|id| {
            rooms
                .iter()
                .find(|r| r.members.iter().any(|m| m.uuid == id))
        })
        .or_else(|| rooms.iter().find(|r| r.playing))
        .or(rooms.first());
    let alone: Vec<&Speaker> = rooms
        .iter()
        .filter(|r| sel.is_none_or(|s| s.id != r.id))
        .flat_map(|r| r.members.iter())
        .collect();
    let ctx = minijinja::context! { section => "sonos",
        user => Serde(user), rooms => Serde(&rooms), sel => Serde(sel), others => Serde(&alone),
        choices => Serde(&choices(&conn, user.id)?),
        can_start => account(&conn, user.id)?.is_some(), msg, err,
    };
    Ok(app.render("rooms.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct PageQuery {
    /// The selected group, by any of its speakers' UUIDs.
    g: Option<String>,
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Query(q): Query<PageQuery>,
) -> Result<Response, AppError> {
    tokio::task::spawn_blocking(move || render(&app, &user, q.g.as_deref(), false, None, None))
        .await?
}

/// `GET /speakers/icon/<uuid>`: the speaker's model icon, fetched from it once.
pub async fn icon(Path(uuid): Path<String>, _user: User) -> Result<Response, AppError> {
    tokio::task::spawn_blocking(move || {
        let cached = ICONS
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|m| m.get(&uuid).cloned());
        let bytes = match cached {
            Some(b) => Some(b),
            None => {
                let member = groups(false)
                    .into_iter()
                    .flat_map(|g| g.members)
                    .find(|m| m.uuid == uuid);
                // Asks the speaker what it is, if no page has yet.
                let path = member
                    .as_ref()
                    .and_then(|m| devices(&[m]).remove(&uuid))
                    .and_then(|d| d.icon);
                match (member, path) {
                    (Some(m), Some(p)) => upnp::image(&m.ip, &p).ok().inspect(|b| {
                        ICONS
                            .lock()
                            .unwrap()
                            .get_or_insert_with(HashMap::new)
                            .insert(uuid.clone(), b.clone());
                    }),
                    _ => None,
                }
            }
        };
        Ok(match bytes {
            Some(b) => (
                [
                    (header::CONTENT_TYPE, "image/png"),
                    (header::CACHE_CONTROL, "private, max-age=86400"),
                ],
                b,
            )
                .into_response(),
            None => super::not_found(),
        })
    })
    .await?
}

#[derive(Deserialize)]
pub struct Act {
    action: String,
    volume: Option<u8>,
    program: Option<String>,
    item: Option<i64>,
    /// `add`: the speaker to bring into this group.
    speaker: Option<String>,
    /// The group selected on the page, to keep it selected.
    g: Option<String>,
}

/// One call to a speaker, for grouping.
#[derive(Debug, PartialEq)]
enum Step {
    /// The speaker at this address hands its group to that UUID and leaves it.
    HandOver(String, String),
    /// The speaker at this address joins the group that UUID leads.
    Join(String, String),
    /// The speaker at this address plays on its own.
    Leave(String),
}

fn find<'a>(
    groups: &'a [upnp::Group],
    uuid: &str,
) -> anyhow::Result<(&'a upnp::Group, &'a upnp::Member)> {
    groups
        .iter()
        .find_map(|g| g.members.iter().find(|m| m.uuid == uuid).map(|m| (g, m)))
        .ok_or_else(|| {
            anyhow::anyhow!("That speaker isn't there any more; the list has been refreshed.")
        })
}

/// Bring speaker `uuid` into the group `coordinator` leads. A speaker leading a group of
/// its own hands that group over first, so only it moves.
fn add_steps(groups: &[upnp::Group], coordinator: &str, uuid: &str) -> anyhow::Result<Vec<Step>> {
    let (from, m) = find(groups, uuid)?;
    find(groups, coordinator)?;
    if from.coordinator.uuid == coordinator {
        return Ok(Vec::new());
    }
    let mut steps = Vec::new();
    if from.coordinator.uuid == uuid
        && let Some(next) = from.members.iter().find(|o| o.uuid != uuid)
    {
        steps.push(Step::HandOver(m.ip.clone(), next.uuid.clone()));
    }
    steps.push(Step::Join(m.ip.clone(), coordinator.to_string()));
    Ok(steps)
}

/// Take speaker `uuid` out of its group. The group's leader hands it to the next speaker
/// (alphabetically) first, so the music carries on there.
fn leave_steps(groups: &[upnp::Group], uuid: &str) -> anyhow::Result<Vec<Step>> {
    let (from, m) = find(groups, uuid)?;
    Ok(if from.members.len() < 2 {
        Vec::new()
    } else if from.coordinator.uuid == uuid {
        let next = from
            .members
            .iter()
            .find(|o| o.uuid != uuid)
            .expect("two members");
        vec![Step::HandOver(m.ip.clone(), next.uuid.clone())]
    } else {
        vec![Step::Leave(m.ip.clone())]
    })
}

fn run(steps: Vec<Step>) -> anyhow::Result<()> {
    for s in steps {
        match s {
            Step::HandOver(ip, to) => upnp::hand_over(&ip, &to)?,
            Step::Join(ip, coordinator) => upnp::join(&ip, &coordinator)?,
            Step::Leave(ip) => upnp::leave(&ip)?,
        }
    }
    Ok(())
}

/// Bump a queue's version so the speaker refetches its window.
fn changed(conn: &Connection, queue: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE sonos_queue SET version = version + 1, updated_at = datetime('now') WHERE id = ?",
        [queue],
    )?;
    Ok(())
}

/// Remove or move `item` in the queue the room is playing `playing` from; `false` if
/// it can't be (played, playing, already on its way, or not in that queue).
fn edit_queue(
    conn: &mut Connection,
    playing: i64,
    action: &str,
    item: i64,
) -> anyhow::Result<bool> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let Some((queue, _, playing_pos)) = queue_of(&tx, playing)? else {
        return Ok(false);
    };
    // The song after the one playing is locked: edits start after it.
    let floor: i64 = tx.query_row(
        "SELECT coalesce(min(pos), ?2) FROM sonos_queue_item WHERE queue_id = ?1 AND pos > ?2",
        params![queue, playing_pos],
        |r| r.get(0),
    )?;
    let pos: Option<i64> = tx
        .query_row(
            "SELECT pos FROM sonos_queue_item WHERE id = ? AND queue_id = ?",
            params![item, queue],
            |r| r.get(0),
        )
        .optional()?;
    let Some(pos) = pos.filter(|p| *p > floor) else {
        return Ok(false);
    };
    match action {
        "remove" => {
            tx.execute("DELETE FROM sonos_queue_item WHERE id = ?", [item])?;
        }
        "up" | "down" => {
            let neighbour: Option<(i64, i64)> = tx
                .query_row(
                    if action == "up" {
                        "SELECT id, pos FROM sonos_queue_item WHERE queue_id = ?1 AND pos < ?2 AND pos > ?3 ORDER BY pos DESC LIMIT 1"
                    } else {
                        "SELECT id, pos FROM sonos_queue_item WHERE queue_id = ?1 AND pos > ?2 AND ?3 = ?3 ORDER BY pos LIMIT 1"
                    },
                    params![queue, pos, floor],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((other, other_pos)) = neighbour else {
                return Ok(true);
            };
            tx.execute(
                "UPDATE sonos_queue_item SET pos = ? WHERE id = ?",
                params![other_pos, item],
            )?;
            tx.execute(
                "UPDATE sonos_queue_item SET pos = ? WHERE id = ?",
                params![pos, other],
            )?;
        }
        _ => return Ok(false),
    }
    changed(&tx, queue)?;
    tx.commit()?;
    Ok(true)
}

/// `POST /speakers/<coordinator uuid>` with an `action`.
pub async fn act(
    State(app): State<Shared>,
    user: User,
    Path(room): Path<String>,
    Form(f): Form<Act>,
) -> Result<Response, AppError> {
    tokio::task::spawn_blocking(move || {
        let mut selected = f.g.clone().unwrap_or_else(|| room.clone());
        let mut regrouped = false;
        // What the action should lead to, to wait for its event (sonos_live).
        let mut expect: Option<Box<dyn Fn(&[Group], &dyn Fn(&str) -> Option<NowPlaying>) -> bool + Send>> = None;
        let before = super::sonos_live::now(&room);
        let outcome: anyhow::Result<Option<String>> = (|| {
            let all = groups(false);
            // Grouping acts on one speaker, which needn't lead its group.
            if f.action == "leave" {
                run(leave_steps(&all, &room)?)?;
                regrouped = true;
                let who = room.clone();
                expect = Some(Box::new(move |gs, _| {
                    gs.iter().any(|g| g.members.len() == 1 && g.coordinator.uuid == who)
                }));
                return Ok(None);
            }
            if f.action == "add" {
                let speaker = f.speaker.clone().unwrap_or_default();
                run(add_steps(&all, &room, &speaker)?)?;
                regrouped = true;
                selected = room.clone();
                let lead = room.clone();
                expect = Some(Box::new(move |gs, _| {
                    gs.iter().any(|g| g.coordinator.uuid == lead && g.members.iter().any(|m| m.uuid == speaker))
                }));
                return Ok(None);
            }
            let Some(g) = all.into_iter().find(|g| g.coordinator.uuid == room) else {
                anyhow::bail!("That room isn't there any more; the list has been refreshed.");
            };
            let ip = g.coordinator.ip.clone();
            let mut conn = app.db()?;
            let lead = room.clone();
            match f.action.as_str() {
                "play" => {
                    // The speaker can refuse (UPnP 501) when what's loaded won't start,
                    // typically another service's stream it can't reach: say so plainly.
                    if let Err(e) = upnp::play(&ip) {
                        let what = before
                            .as_ref()
                            .map(|n| n.title.trim().to_string())
                            .filter(|t| !t.is_empty())
                            .or_else(|| upnp::source_title(&ip))
                            .map_or("what's loaded".to_string(), |t| format!("“{t}”"));
                        let code = e.to_string();
                        let code = code.rsplit_once("(UPnP").map_or("", |(_, c)| c.trim_end_matches(')'));
                        let theirs = before
                            .as_ref()
                            .is_some_and(|n| n.item.is_none() && program_of(&n.source_uri).is_none());
                        anyhow::bail!(
                            "{} wouldn't play {what}: the speaker turned it down (UPnP{code}).{}",
                            g.name(),
                            if theirs {
                                " It's from another service in the Sonos app, which the speaker may not be able to reach right now. Start it again from the Sonos app, or start a 441khz station here."
                            } else {
                                ""
                            }
                        );
                    }
                    expect = Some(Box::new(move |_, now| {
                        now(&lead).is_some_and(|n| n.state == "PLAYING" || n.state == "TRANSITIONING")
                    }));
                }
                "pause" => {
                    upnp::pause(&ip)?;
                    expect = Some(Box::new(move |_, now| {
                        now(&lead).is_some_and(|n| n.state != "PLAYING" && n.state != "TRANSITIONING")
                    }));
                }
                "next" => {
                    upnp::next(&ip)?;
                    let was = before.as_ref().map(|b| (b.title.clone(), b.item.clone()));
                    expect = Some(Box::new(move |_, now| {
                        now(&lead).is_some_and(|n| Some((n.title.clone(), n.item.clone())) != was)
                    }));
                }
                "volume" => {
                    let v = f.volume.unwrap_or(0).min(100);
                    upnp::set_volume(&ip, v)?;
                    expect = Some(Box::new(move |_, now| now(&lead).is_some_and(|n| n.volume == Some(v))));
                }
                "start" => {
                    let id = f.program.unwrap_or_default();
                    let Some(p) = Program::parse(&id) else {
                        anyhow::bail!("Pick a station or DJ to start.");
                    };
                    let name = start(&conn, user.id, &ip, p)?;
                    let uri = p.id().replace(':', "%3a");
                    expect = Some(Box::new(move |_, now| {
                        now(&lead).is_some_and(|n| n.source_uri.to_lowercase().contains(&uri))
                    }));
                    return Ok(Some(format!("Started {name} in {}.", g.name())));
                }
                "remove" | "up" | "down" => {
                    let item = f.item.unwrap_or(0);
                    // The room's queue is the one holding the song it's playing now.
                    let playing = upnp::now_playing(&ip)?
                        .item
                        .as_deref()
                        .and_then(item_number)
                        .unwrap_or(0);
                    if !edit_queue(&mut conn, playing, &f.action, item)? {
                        anyhow::bail!("That song is next, already played, or no longer in this room's queue.");
                    }
                }
                _ => anyhow::bail!("Unknown action."),
            }
            Ok(None)
        })();
        // Show the result once the speakers say it happened (their events), not before;
        // without events, give a regrouping a moment to settle.
        if outcome.is_ok()
            && let Some(ready) = expect
        {
            let live = super::sonos_live::groups().is_some();
            if (!live || !super::sonos_live::wait_until(Duration::from_secs(3), ready))
                && regrouped
            {
                std::thread::sleep(Duration::from_millis(700));
            }
        }
        match outcome {
            Ok(msg) => render(&app, &user, Some(&selected), regrouped, msg, None),
            Err(e) => render(&app, &user, Some(&selected), true, None, Some(format!("{e:#}"))),
        }
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_read_from_room_uris() {
        assert_eq!(
            program_of("x-sonosapi-radio:smapicontainer%3ac1?sid=1895&flags=0&sn=154"),
            Some(Program::Collection(1))
        );
        assert_eq!(
            program_of("x-sonosapi-radio:smapicontainer%3a3?sid=1895"),
            Some(Program::Station(3))
        );
        assert_eq!(program_of("x-rincon-queue:RINCON_X#0"), None);
        assert_eq!(program_of("x-sonosapi-radio:station%3a1?sid=1895"), None);
    }

    #[test]
    fn the_fullest_view_of_the_house_wins() {
        let m = |n: &str| upnp::Member {
            uuid: n.into(),
            ip: String::new(),
            name: n.into(),
        };
        let g = |names: &[&str]| upnp::Group {
            coordinator: m(names[0]),
            members: names.iter().map(|n| m(n)).collect(),
        };
        let stale = vec![g(&["A", "B"]), g(&["C"])];
        let full = vec![g(&["A", "B"]), g(&["C"]), g(&["Office"])];
        let picked = pick_fullest(vec![stale.clone(), full, stale]);
        assert_eq!(picked.len(), 3);
        assert!(pick_fullest(Vec::new()).is_empty());
    }

    #[test]
    fn grouping_moves_one_speaker_and_keeps_the_music() {
        let m = |n: &str| upnp::Member {
            uuid: n.into(),
            ip: format!("ip-{n}"),
            name: n.into(),
        };
        let g = |coord: &str, names: &[&str]| upnp::Group {
            coordinator: m(coord),
            members: names.iter().map(|n| m(n)).collect(),
        };
        let all = vec![g("B", &["A", "B", "C"]), g("D", &["D"])];
        let ip = |n: &str| format!("ip-{n}");
        // A plain member joins another group directly.
        assert_eq!(
            add_steps(&all, "D", "A").unwrap(),
            [Step::Join(ip("A"), "D".into())]
        );
        // A group's leader hands it over first, so the rest keep playing.
        assert_eq!(
            add_steps(&all, "D", "B").unwrap(),
            [
                Step::HandOver(ip("B"), "A".into()),
                Step::Join(ip("B"), "D".into())
            ]
        );
        assert_eq!(add_steps(&all, "B", "C").unwrap(), []); // already there
        assert_eq!(add_steps(&all, "D", "D").unwrap(), []);
        assert!(add_steps(&all, "D", "Z").is_err());
        assert!(add_steps(&all, "Z", "A").is_err());
        assert_eq!(leave_steps(&all, "C").unwrap(), [Step::Leave(ip("C"))]);
        assert_eq!(
            leave_steps(&all, "B").unwrap(),
            [Step::HandOver(ip("B"), "A".into())]
        );
        assert_eq!(leave_steps(&all, "D").unwrap(), []); // on its own already
    }

    #[test]
    fn upcoming_songs_can_be_removed_and_moved() {
        let dir = std::env::temp_dir().join(format!("khz-rooms-test-{}", std::process::id()));
        let mut conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x');
             INSERT INTO sonos_queue (id, player, user_id, container) VALUES
               (1, 'RINCON_X:1', 1, 'smapicontainer:1'), (2, 'RINCON_X:2', 1, 'smapicontainer:2');
             INSERT INTO sonos_queue_item (id, queue_id, pos, track_id) VALUES
               (1, 1, 1, 'a'), (2, 1, 2, 'b'), (3, 1, 3, 'c'), (4, 1, 4, 'd'), (5, 1, 5, 'e'),
               (6, 2, 1, 'x');",
        )
        .unwrap();
        let order = |c: &Connection| -> Vec<String> {
            c.prepare("SELECT track_id FROM sonos_queue_item WHERE queue_id = 1 ORDER BY pos")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        // Playing b (item 2): a has played, c is on its way; d and e can change.
        for locked in [1, 2, 3] {
            assert!(!edit_queue(&mut conn, 2, "remove", locked).unwrap());
        }
        assert!(edit_queue(&mut conn, 2, "up", 5).unwrap());
        assert_eq!(order(&conn), ["a", "b", "c", "e", "d"]);
        // Up stops below the locked song.
        assert!(edit_queue(&mut conn, 2, "up", 5).unwrap());
        assert_eq!(order(&conn), ["a", "b", "c", "e", "d"]);
        assert!(edit_queue(&mut conn, 2, "remove", 4).unwrap());
        assert_eq!(order(&conn), ["a", "b", "c", "e"]);
        // Another session's song can't be touched from this room.
        assert!(!edit_queue(&mut conn, 2, "remove", 6).unwrap());
        let (_, list) = upcoming(&conn, 2).unwrap();
        assert_eq!(
            list.iter().map(|u| (u.item, u.locked)).collect::<Vec<_>>(),
            [(3, true), (5, false)]
        );
        let v: i64 = conn
            .query_row("SELECT version FROM sonos_queue WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(v, 1 + 2); // a move and a removal; the move that went nowhere changed nothing
        std::fs::remove_dir_all(dir).unwrap();
    }
}
