//! Managing accounts from the browser (admins). The CLI's `khz user add` does the same.

use super::auth::{User, set_password};
use super::library::encode;
use super::{AppError, Shared};
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::value::Serde;
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct Account {
    id: i64,
    name: String,
    admin: bool,
    created_at: String,
    last_seen: Option<String>,
    me: bool,
}

#[derive(Deserialize)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, "Only an admin can manage accounts.").into_response()
}

fn back(msg: Result<String, String>) -> Response {
    let q = match msg {
        Ok(m) => format!("msg={}", encode(&m)),
        Err(e) => format!("err={}", encode(&e)),
    };
    Redirect::to(&format!("/users?{q}")).into_response()
}

pub async fn list(
    State(app): State<Shared>,
    user: User,
    Query(f): Query<Flash>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    let conn = app.db()?;
    let accounts: Vec<Account> = conn
        .prepare(
            "SELECT u.id, u.name, u.admin, u.created_at, (SELECT max(last_seen) FROM session s WHERE s.user_id = u.id)
             FROM user u ORDER BY lower(u.name)",
        )?
        .query_map([], |r| {
            let id: i64 = r.get(0)?;
            Ok(Account { id, name: r.get(1)?, admin: r.get(2)?, created_at: r.get(3)?, last_seen: r.get(4)?, me: id == user.id })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let ctx = minijinja::context! { user => Serde(&user), accounts => Serde(&accounts), msg => f.msg, err => f.err, section => "maintenance" };
    Ok(app.render("users.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct CreateForm {
    name: String,
    password: String,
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
            "{name} already exists; use Reset password."
        ))));
    }
    // Playlists live in a folder named after the user, so the same rules apply.
    if let Err(e) = crate::playlist::check_name(name) {
        return Ok(back(Err(
            format!("{e:#}").replace("playlist name", "user name")
        )));
    }
    match set_password(&conn, name, &f.password, Some(f.admin.is_some())) {
        Ok(_) => Ok(back(Ok(format!("Created {name}.")))),
        Err(e) => Ok(back(Err(format!("{e:#}")))),
    }
}

#[derive(Deserialize)]
pub struct ManageForm {
    action: String,
    password: Option<String>,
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
        "password" => match set_password(&conn, &name, f.password.as_deref().unwrap_or(""), None) {
            Ok(_) => Ok(back(Ok(format!(
                "New password set for {name}; their old sessions are signed out."
            )))),
            Err(e) => Ok(back(Err(format!("{e:#}")))),
        },
        "admin" => {
            if admin && admins <= 1 {
                return Ok(back(Err("There must be at least one admin.".into())));
            }
            conn.execute("UPDATE user SET admin = NOT admin WHERE id = ?", [id])?;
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
            Ok(back(Ok(format!(
                "Deleted {name}. Their collections are now public."
            ))))
        }
        _ => Ok(StatusCode::BAD_REQUEST.into_response()),
    }
}
