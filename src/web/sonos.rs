//! Linking Sonos to your 441khz account. Adding 441khz in the Sonos app opens
//! `/sonos/link?code=…` on your phone; you confirm it signed in, and Sonos collects a
//! token for your account (smapi.rs). `/sonos` lists your linked systems.
//!
//! The current Sonos app (iOS, late 2026) never opens that page, so `/sonos` also lists
//! Sonos systems waiting to link right now. A household ID looks like
//! `Sonos_<home>_<account>`; attempts from a home that's already linked here get a Link
//! button, others are shown to admins only, with a warning (anyone on the internet can
//! start a link).
//!
//! On the gateway, one Sonos integration serves every home: the gateway hands out the
//! link codes and sends the Sonos app here when this home's speakers are in the Sonos
//! household linking (gateway::households reports them). Linking claims the code at the
//! gateway for this home; nothing about it is stored here before.

use super::auth::User;
use super::{AppError, Shared};
use axum::Form;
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

#[derive(Serialize)]
struct Waiting {
    code: String,
    household: String,
    created_at: String,
    known: bool,
}

/// `Sonos_<home>_<account>` → `Sonos_<home>`.
fn home(household: &str) -> &str {
    match household.rsplit_once('_') {
        Some((h, _)) if h.contains('_') => h,
        _ => household,
    }
}

/// Unclaimed codes from the last 10 minutes; unknown homes only for admins.
fn waiting(conn: &rusqlite::Connection, user: &User) -> rusqlite::Result<Vec<Waiting>> {
    let homes: Vec<String> = conn
        .prepare("SELECT DISTINCT household FROM sonos_link")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let homes: Vec<&str> = homes.iter().map(|h| home(h)).collect();
    let all: Vec<Waiting> = conn
        .prepare(
            "SELECT code, household, created_at FROM sonos_link_code
             WHERE user_id IS NULL AND created_at >= datetime('now', '-10 minutes')
             ORDER BY created_at DESC LIMIT 20",
        )?
        .query_map([], |r| {
            let household: String = r.get(1)?;
            Ok(Waiting {
                code: r.get(0)?,
                known: false,
                household,
                created_at: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(all
        .into_iter()
        .map(|w| Waiting {
            known: homes.contains(&home(&w.household)),
            ..w
        })
        .filter(|w| w.known || user.admin)
        .collect())
}

#[derive(Deserialize)]
pub struct PageQuery {
    code: Option<String>,
    msg: Option<String>,
}

fn render(
    app: &Shared,
    user: &User,
    code: Option<String>,
    state: &str,
    msg: Option<String>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let ctx = minijinja::context! { section => "account",
        user => Serde(user), links => Serde(&links(&conn, user)?), code, state, msg,
        waiting => Serde(&waiting(&conn, user)?),
    };
    Ok(app.render("sonos.html", ctx)?.into_response())
}

/// A code this server doesn't know may be one the gateway handed out: claim it there
/// for `user`. false = the gateway doesn't have it waiting either.
fn claim(app: &Shared, code: &str, user: i64) -> anyhow::Result<bool> {
    let Some((url, key)) = &app.cfg.gateway else {
        return Ok(false);
    };
    if code.is_empty() || code.len() > 32 {
        return Ok(false);
    }
    let Some((household, device)) = super::gateway::claim_link(url, key, code)? else {
        return Ok(false);
    };
    app.db()?.execute(
        "INSERT OR REPLACE INTO sonos_link_code (code, device, household, user_id, gateway)
         VALUES (?, ?, ?, ?, 1)",
        params![code, device, household, user],
    )?;
    Ok(true)
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Query(q): Query<PageQuery>,
) -> Result<Response, AppError> {
    render(&app, &user, None, "", q.msg)
}

/// Is this code waiting to be confirmed? `fresh` = asked for in the last hour, unclaimed.
fn code_state(conn: &rusqlite::Connection, code: &str) -> rusqlite::Result<&'static str> {
    use rusqlite::OptionalExtension;
    let row: Option<Option<i64>> = conn
        .query_row(
            "SELECT user_id FROM sonos_link_code WHERE code = ? AND created_at >= datetime('now', '-1 hour')",
            [code],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match row {
        None => "unknown",
        Some(None) => "fresh",
        Some(Some(_)) => "claimed",
    })
}

pub async fn link_page(
    State(app): State<Shared>,
    user: User,
    Query(q): Query<PageQuery>,
) -> Result<Response, AppError> {
    let code = q.code.unwrap_or_default().trim().to_uppercase();
    let mut state = code_state(&app.db()?, &code)?;
    if state == "unknown" && app.cfg.gateway.is_some() && !code.is_empty() {
        state = "fresh"; // probably the gateway's: checked when you confirm
    }
    render(&app, &user, Some(code), state, None)
}

#[derive(Deserialize)]
pub struct LinkForm {
    code: String,
}

pub async fn link(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<LinkForm>,
) -> Result<Response, AppError> {
    let code = f.code.trim().to_uppercase();
    if code_state(&app.db()?, &code)? == "unknown" {
        let (a, c, u) = (app.clone(), code.clone(), user.id);
        let state = if tokio::task::spawn_blocking(move || claim(&a, &c, u)).await?? {
            "done"
        } else {
            "unknown"
        };
        return render(&app, &user, Some(code), state, None);
    }
    let n = app.db()?.execute(
        "UPDATE sonos_link_code SET user_id = ? WHERE code = ? AND user_id IS NULL AND created_at >= datetime('now', '-1 hour')",
        params![user.id, code],
    )?;
    let state = if n == 1 {
        "done"
    } else {
        code_state(&app.db()?, &code)?
    };
    render(&app, &user, Some(code), state, None)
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

#[cfg(test)]
mod tests {
    #[test]
    fn home_strips_the_account_suffix() {
        assert_eq!(super::home("Sonos_abc_12ef"), "Sonos_abc");
        assert_eq!(super::home("Sonos_abc"), "Sonos_abc");
        assert_eq!(super::home("x"), "x");
    }
}
