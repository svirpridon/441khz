//! Managing users from the browser (admins). Someone new gets an invite link from the
//! gateway: whoever signs in there with it becomes that user.

use super::auth::User;
use super::library::encode;
use super::{AppError, Shared, gateway};
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(super) struct Account {
    id: i64,
    name: String,
    admin: bool,
    last_seen: Option<String>,
    me: bool,
    /// What they sign in with.
    email: Option<String>,
    /// Signs in through the provider in `[oidc]`.
    oidc: bool,
    invited: bool,
    /// Their invite link, if it was made since the server started.
    invite: Option<String>,
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, "Only an admin can manage accounts.").into_response()
}

fn back(msg: Result<String, String>) -> Response {
    let q = match msg {
        Ok(m) => format!("msg={}", encode(&m)),
        Err(e) => format!("err={}", encode(&e)),
    };
    Redirect::to(&format!("/maintenance?{q}")).into_response()
}

/// Everyone with an account, for Maintenance.
pub(super) fn accounts(
    app: &Shared,
    conn: &Connection,
    user: &User,
) -> rusqlite::Result<Vec<Account>> {
    let invites = app.link.invites.lock().unwrap_or_else(|p| p.into_inner());
    conn.prepare(
        "SELECT u.id, u.name, u.admin, (SELECT max(last_seen) FROM session s WHERE s.user_id = u.id),
                u.email, u.invited, u.oidc IS NOT NULL
         FROM user u ORDER BY lower(u.name)",
    )?
    .query_map([], |r| {
        let id: i64 = r.get(0)?;
        Ok(Account {
            id,
            name: r.get(1)?,
            admin: r.get(2)?,
            last_seen: r.get(3)?,
            me: id == user.id,
            email: r.get(4)?,
            invited: r.get(5)?,
            oidc: r.get(6)?,
            invite: invites.get(&id).filter(|_| r.get(5) == Ok(true)).cloned(),
        })
    })?
    .collect()
}

/// A new user, with their own Library (main collection), guided from the whole library.
pub(super) fn add(
    conn: &Connection,
    name: &str,
    admin: bool,
    invited: bool,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO user (name, admin, invited) VALUES (?, ?, ?)",
        params![name, admin, invited],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO collection (name, owner, main, guided, guide_since)
         VALUES ('Library', ?, 1, 1, datetime('now'))",
        [id],
    )?;
    Ok(id)
}

/// Make the invite link for a user waiting for someone, and keep it to show.
async fn invite(app: &Shared, id: i64, name: &str) -> Result<Response, AppError> {
    let a = app.clone();
    Ok(
        match tokio::task::spawn_blocking(move || gateway::invite(&a, id)).await? {
            Ok(url) => {
                let mut links = app.link.invites.lock().unwrap_or_else(|p| p.into_inner());
                links.insert(id, url);
                back(Ok(format!(
                    "{name}'s invite link is under Users: send it to them."
                )))
            }
            Err(e) => back(Err(format!("No invite link for {name} yet: {e:#}"))),
        },
    )
}

#[derive(Deserialize)]
pub struct CreateForm {
    name: String,
    admin: Option<String>,
}

pub async fn create(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<CreateForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    let conn = app.db()?;
    let name = f.name.trim();
    let exists: bool = conn.query_row(
        "SELECT count(*) > 0 FROM user WHERE name = ?",
        [name],
        |r| r.get(0),
    )?;
    if exists {
        return Ok(back(Err(format!(
            "{name} already exists; use Invite beside their name."
        ))));
    }
    // Playlists live in a folder named after the user, so the same rules apply.
    if let Err(e) = crate::playlist::check_name(name) {
        return Ok(back(Err(
            format!("{e:#}").replace("playlist name", "user name")
        )));
    }
    let id = add(&conn, name, f.admin.is_some(), true)?;
    drop(conn);
    invite(&app, id, name).await
}

#[derive(Deserialize)]
pub struct ManageForm {
    action: String,
}

pub async fn manage(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Form(f): Form<ManageForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    let conn = app.db()?;
    let Some((name, admin)) = conn
        .query_row("SELECT name, admin FROM user WHERE id = ?", [id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
        })
        .ok()
    else {
        return Ok(back(Err("No such account.".into())));
    };
    let admins: i64 = conn.query_row("SELECT count(*) FROM user WHERE admin = 1", [], |r| {
        r.get(0)
    })?;
    match f.action.as_str() {
        "invite" => {
            if id == user.id {
                return Ok(back(Err("That's you, and you're signed in.".into())));
            }
            // Whoever had their account signs out, and can't sign in as them again. Someone
            // with none (who signs in through `[oidc]`) is only being given one.
            let had = conn.execute(
                "UPDATE user SET account = NULL, email = NULL, oidc = NULL WHERE id = ? AND account IS NOT NULL",
                [id],
            )?;
            if had > 0 {
                conn.execute("DELETE FROM session WHERE user_id = ?", [id])?;
            }
            conn.execute("UPDATE user SET invited = 1 WHERE id = ?", [id])?;
            drop(conn);
            invite(&app, id, &name).await
        }
        "admin" => {
            if admin && admins <= 1 {
                return Ok(back(Err("There must be at least one admin.".into())));
            }
            conn.execute("UPDATE user SET admin = NOT admin WHERE id = ?", [id])?;
            app.link.changed.notify_one();
            Ok(back(Ok(format!(
                "{name} is {} an admin.",
                if admin { "no longer" } else { "now" }
            ))))
        }
        "delete" => {
            if id == user.id {
                return Ok(back(Err("You can't delete your own account.".into())));
            }
            if admin && admins <= 1 {
                return Ok(back(Err("There must be at least one admin.".into())));
            }
            // Their collections become public rather than vanishing (ON DELETE SET NULL);
            // sessions and personal data go with the account.
            conn.execute("DELETE FROM user WHERE id = ?", params![id])?;
            app.link.changed.notify_one();
            Ok(back(Ok(format!(
                "Deleted {name}. Their collections are now public."
            ))))
        }
        _ => Ok(StatusCode::BAD_REQUEST.into_response()),
    }
}
