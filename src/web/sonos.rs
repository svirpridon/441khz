//! `/sonos`: the Sonos systems linked to your account. Linking happens at the gateway,
//! which the Sonos app opens: you sign in there, and it tells this server who is linking
//! (gateway.rs); Sonos then collects a token for that user (smapi.rs).

use super::auth::User;
use super::{AppError, Shared};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::value::Serde;
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct Link {
    id: i64,
    owner: String,
    household: String,
    created_at: String,
    last_used: Option<String>,
    mine: bool,
}

fn links(conn: &rusqlite::Connection, user: &User) -> rusqlite::Result<Vec<Link>> {
    conn.prepare(
        "SELECT l.rowid, u.name, l.household, l.created_at, l.last_used, l.user_id = ?1
         FROM sonos_link l JOIN user u ON u.id = l.user_id
         WHERE l.user_id = ?1 OR ?2 ORDER BY l.user_id != ?1, u.name, l.created_at",
    )?
    .query_map(params![user.id, user.admin], |r| {
        Ok(Link {
            id: r.get(0)?,
            owner: r.get(1)?,
            household: r.get(2)?,
            created_at: r.get(3)?,
            last_used: r.get(4)?,
            mine: r.get(5)?,
        })
    })?
    .collect()
}

#[derive(Deserialize)]
pub struct PageQuery {
    msg: Option<String>,
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Query(q): Query<PageQuery>,
) -> Result<Response, AppError> {
    let ctx = minijinja::context! { section => "account", user => Serde(&user),
        links => Serde(&links(&app.db()?, &user)?), msg => q.msg,
    };
    Ok(app.render("sonos.html", ctx)?.into_response())
}

pub async fn unlink(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let n = app.db()?.execute(
        "DELETE FROM sonos_link WHERE rowid = ? AND (user_id = ? OR ?)",
        params![id, user.id, user.admin],
    )?;
    if n == 0 {
        return Ok((StatusCode::NOT_FOUND, "No such link.").into_response());
    }
    Ok(
        Redirect::to("/sonos?msg=Unlinked.+That+Sonos+system+will+ask+you+to+sign+in+again.")
            .into_response(),
    )
}
