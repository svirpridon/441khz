//! `khz serve`: the web UI and JSON API. Server-rendered pages (minijinja + HTMX) with one
//! persistent player; templates and static files are compiled into the binary.

mod auth;
mod covers;
mod edit;
mod events;
mod find;
mod gateway;
mod guide;
mod library;
mod lists;
mod maintenance;
mod mcp;
mod oidc;
mod previews;
mod ratings;
mod review;
mod rooms;
mod setup;
mod signed;
mod smapi;
mod songs;
mod sonos;
mod sonos_live;
mod sonos_queue;
mod sonos_reports;
mod split;
mod stations;
mod stats;
mod stream;
mod strips;
mod users;

pub use auth::new_signin_link;
pub use mcp::{new_token, revoke_token, tokens};
pub use setup::base;

use crate::config::Config;
use crate::db;
use anyhow::Result;
use axum::Router;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use minijinja::Environment;
use rusqlite::Connection;
use std::sync::Arc;

pub struct App {
    pub cfg: Config,
    env: Environment<'static>,
    /// Held while anything changes library files, so changes never interleave.
    pub writer: std::sync::Mutex<()>,
    /// Signs links for speakers (see signed.rs).
    pub sign_key: Vec<u8>,
    /// This server and the gateway (setup.rs).
    pub link: setup::Link,
}

pub type Shared = Arc<App>;

/// Where this server's covers are on the gateway (`/s/<server ID>`), for URLs in Sonos's
/// XML; "" when not reached through it.
pub fn forwarded_prefix(headers: &axum::http::HeaderMap) -> &str {
    let p = headers
        .get("x-forwarded-prefix")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let ok = p.starts_with('/')
        && p.len() <= 100
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '/' || c == '_' || c == '-');
    if ok { p } else { "" }
}

impl App {
    /// A connection per request: SQLite opens in microseconds, and WAL lets readers run
    /// alongside a writer.
    pub fn db(&self) -> Result<Connection> {
        db::connect(&self.cfg.db_path())
    }

    pub fn render(&self, name: &str, ctx: minijinja::Value) -> Result<Html<String>, AppError> {
        Ok(Html(self.env.get_template(name)?.render(ctx)?))
    }
}

pub async fn serve(cfg: Config) -> Result<()> {
    let listen = cfg.listen.clone();
    db::open(&cfg.db_path())?; // apply migrations once, up front
    let mut env = templates()?;
    // Collections to sort, for the gear's dot, looked up when a page renders.
    let db_path = cfg.db_path();
    env.add_function("guides_waiting", move |user: i64| -> minijinja::Value {
        let list = db::connect(&db_path).ok().and_then(|c| {
            let u = c
                .query_row(
                    "SELECT id, name, admin FROM user WHERE id = ?",
                    [user],
                    |r| {
                        Ok(auth::User {
                            id: r.get(0)?,
                            name: r.get(1)?,
                            admin: r.get(2)?,
                        })
                    },
                )
                .ok()?;
            guide::waiting(&c, &u).ok()
        });
        minijinja::Value::from(minijinja::value::Serde(list.unwrap_or_default()))
    });
    // Review cards newly offered, for the gear's dot (admins only ask).
    let db_path = cfg.db_path();
    env.add_function("review_offered", move || -> i64 {
        db::connect(&db_path)
            .ok()
            .and_then(|c| covers::offered(&c).ok())
            .unwrap_or(0)
    });
    let sign_key = signed::load_key(&cfg.data)?;
    let app = Arc::new(App {
        cfg,
        env,
        writer: std::sync::Mutex::new(()),
        sign_key,
        link: setup::Link::new()?,
    });
    let router = Router::new()
        .route("/", get(stations::list))
        .route("/album/{*key}", get(library::album))
        .route("/catalog", get(library::catalog_albums))
        .route("/catalog/artists", get(library::catalog_artists))
        .route("/catalog/genres", get(library::catalog_genres))
        .route("/edit/{*key}", get(edit::page).post(edit::save))
        .route(
            "/cover-upload/{*key}",
            post(edit::cover).layer(axum::extract::DefaultBodyLimit::max(25 * 1024 * 1024)),
        )
        .route("/guide/{id}", get(guide::page).post(guide::decide))
        .route("/guide/{id}/settings", post(guide::settings))
        .route("/collections", get(lists::list).post(lists::create))
        .route("/collections/add", post(lists::add))
        .route("/collections/remove", post(lists::remove))
        .route(
            "/collection/{id}",
            get(library::collection_albums).post(lists::manage),
        )
        .route("/collection/{id}/artists", get(library::collection_artists))
        .route("/collection/{id}/genres", get(library::collection_genres))
        .route(
            "/collection/{id}/songs",
            get(songs::page).post(songs::change),
        )
        .route("/api/collection/{id}/tracks", get(lists::collection_tracks))
        .route("/speakers", get(rooms::page))
        .route("/speakers/{id}", post(rooms::act))
        .route("/speakers/icon/{uuid}", get(rooms::icon))
        .route("/api/speakers", get(rooms::targets))
        .route("/api/speakers/{id}/play", post(rooms::send))
        .route(
            "/upnp/notify/{uuid}/{service}",
            axum::routing::any(sonos_live::post),
        )
        .route("/stations", get(stations::list).post(stations::create))
        .route("/stations/{id}", get(stations::page).post(stations::manage))
        .route("/api/dj", post(stations::dj))
        .route(
            "/playlists",
            get(lists::playlists).post(lists::create_playlist),
        )
        .route(
            "/playlist/{owner}/{name}",
            get(lists::playlist_page).post(lists::playlist_edit),
        )
        .route("/api/playlist/{owner}/{name}", get(lists::playlist_tracks))
        .route(
            "/api/playlists",
            get(lists::my_playlists).post(lists::save_queue),
        )
        .route("/split/{*id}", get(split::page))
        .route("/file/{*file}", get(split::file))
        .route("/api/split/{*file}", post(split::save))
        .route("/api/envelope/{*file}", get(split::envelope))
        .route("/review", get(covers::page))
        .route("/review/flags/close", post(covers::close_notes))
        .route("/maintenance", get(maintenance::page))
        .route("/review/proposal/{id}", post(covers::decide))
        .route("/review/cards/later", post(covers::later))
        .route("/review/image/{id}", get(previews::get))
        .route("/review/covers/find", post(covers::find))
        .route("/review/covers/none", post(covers::none))
        .route("/review/covers/{id}/use", post(covers::use_one))
        .route("/review/{id}", get(review::disc))
        .route("/review/{id}/match", post(review::do_match))
        .route("/review/{id}/keep", post(review::keep))
        .route("/review/flag/{id}/ignore", post(review::ignore))
        .route("/cover/{*folder}", get(library::cover))
        .route("/thumb/{*folder}", get(library::thumb))
        .route("/stream/{*id}", get(stream::stream))
        .route("/api/events", post(events::post))
        .route("/api/rating/{*track}", get(ratings::get).put(ratings::put))
        .route("/history", get(events::history))
        .route("/history/stats", get(stats::page))
        .route("/api/export", get(stats::download))
        .route("/users", post(users::create))
        .route("/users/{id}", post(users::manage))
        .route("/smapi", get(smapi::get).post(smapi::post))
        .route(
            "/smapi/{*rest}",
            get(sonos_queue::get).post(sonos_reports::post),
        )
        .route("/sonos", get(sonos::page))
        .route("/sonos/unlink/{id}", post(sonos::unlink))
        .route("/mcp", post(mcp::post).get(mcp::other).delete(mcp::other))
        .route("/healthz", get(healthz))
        .route("/login", get(auth::login_page))
        .route("/auth/start", get(auth::start))
        .route("/auth/callback", get(auth::callback))
        .route("/auth/oidc", get(oidc::start))
        .route("/auth/oidc/callback", get(oidc::callback))
        .route("/signin-link", get(auth::link_page).post(auth::use_link))
        .route("/setup", get(setup::page).post(setup::begin))
        .route("/setup/done", get(setup::done))
        .route("/addresses", post(setup::address))
        .route("/logout", post(auth::logout))
        .route("/static/{name}", get(static_file))
        .layer(axum::middleware::map_response(no_store_html))
        .with_state(app.clone());
    previews::warm(app.clone());
    // Follow the Sonos speakers by their events; they call back on the LAN address.
    if let Some(url) = &app.cfg.speaker_url {
        sonos_live::start(url);
    }
    tokio::spawn(gateway::run(app.clone(), router.clone()));
    tokio::spawn(gateway::keep_synced(app.clone()));
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    eprintln!("441khz listening on http://{listen}");
    if setup::needed(&app)? {
        setup::announce(&app);
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

/// Pages always come fresh from the server: with `no-store`, Back/Forward can't show a
/// stale copy after you changed something (a cover, a split, a collection). Images and
/// audio keep their own caching; their URLs change when their content does.
async fn no_store_html(mut r: Response) -> Response {
    let html = r
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    if html && !r.headers().contains_key(header::CACHE_CONTROL) {
        r.headers_mut().insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    r
}

/// Ctrl-C, or SIGTERM from `podman stop` (as PID 1 in a container, a signal without a
/// handler is ignored and the container would be killed after a timeout).
async fn shutdown() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
    eprintln!("441khz shutting down");
}

/// For the container health check and the reverse proxy: no login, no database work
/// beyond opening it.
async fn healthz(axum::extract::State(app): axum::extract::State<Shared>) -> Response {
    match app
        .db()
        .and_then(|c| Ok(c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?))
    {
        Ok(_) => (StatusCode::OK, format!("ok {}\n", crate::version::long())).into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("database: {e:#}\n"),
        )
            .into_response(),
    }
}

macro_rules! templates {
    ($env:ident, $($name:literal),*) => {
        $( $env.add_template($name, include_str!(concat!("../../web/templates/", $name)))?; )*
    };
}

fn templates() -> Result<Environment<'static>> {
    let mut env = Environment::new();
    templates!(
        env,
        "base.html",
        "login.html",
        "setup.html",
        "albums.html",
        "album.html",
        "artists.html",
        "genres.html",
        "review_disc.html",
        "review_cards.html",
        "maintenance.html",
        "split.html",
        "edit.html",
        "collections.html",
        "playlists.html",
        "playlist.html",
        "guide.html",
        "users.html",
        "plays.html",
        "history.html",
        "rate.html",
        "scopenav.html",
        "stats.html",
        "listen_nav.html",
        "stations.html",
        "station.html",
        "card.html",
        "pick.html",
        "collforms.html",
        "songs.html",
        "results.html",
        "sonos.html",
        "rooms.html"
    );
    env.add_global("version", crate::version::long());
    env.add_filter("q", |s: String| library::encode(&s));
    env.add_filter("dur", |secs: f64| {
        let s = secs.round() as u64;
        if s >= 3600 {
            format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
        } else {
            format!("{}:{:02}", s / 60, s % 60)
        }
    });
    Ok(env)
}

async fn static_file(Path(name): Path<String>) -> Response {
    let (body, mime): (&'static str, &str) = match name.as_str() {
        "htmx.min.js" => (
            include_str!("../../web/static/htmx.min.js"),
            "text/javascript",
        ),
        "player.js" => (
            include_str!("../../web/static/player.js"),
            "text/javascript",
        ),
        "split.js" => (include_str!("../../web/static/split.js"), "text/javascript"),
        "cover.js" => (include_str!("../../web/static/cover.js"), "text/javascript"),
        "speakers.js" => (
            include_str!("../../web/static/speakers.js"),
            "text/javascript",
        ),
        "station.js" => (
            include_str!("../../web/static/station.js"),
            "text/javascript",
        ),
        "glide.js" => (include_str!("../../web/static/glide.js"), "text/javascript"),
        "app.css" => (include_str!("../../web/static/app.css"), "text/css"),
        "browser-brave.svg" => (
            include_str!("../../web/static/browsers/brave.svg"),
            "image/svg+xml",
        ),
        "browser-chrome.svg" => (
            include_str!("../../web/static/browsers/chrome.svg"),
            "image/svg+xml",
        ),
        "browser-edge.svg" => (
            include_str!("../../web/static/browsers/edge.svg"),
            "image/svg+xml",
        ),
        "browser-firefox.svg" => (
            include_str!("../../web/static/browsers/firefox.svg"),
            "image/svg+xml",
        ),
        "browser-opera.svg" => (
            include_str!("../../web/static/browsers/opera.svg"),
            "image/svg+xml",
        ),
        "browser-safari.svg" => (
            include_str!("../../web/static/browsers/safari.svg"),
            "image/svg+xml",
        ),
        "browser-samsung-internet.svg" => (
            include_str!("../../web/static/browsers/samsung-internet.svg"),
            "image/svg+xml",
        ),
        "browser-vivaldi.svg" => (
            include_str!("../../web/static/browsers/vivaldi.svg"),
            "image/svg+xml",
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

/// Any error becomes a 500 with the message; details go to the log.
pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        AppError(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        eprintln!("error: {:#}", self.0);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Something went wrong: {:#}", self.0),
        )
            .into_response()
    }
}

pub fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

/// 32 random bytes as hex, from the kernel.
pub fn random_token() -> Result<String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}
