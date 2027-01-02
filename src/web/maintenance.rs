//! The page behind the gear: what's waiting (Review, collections to sort), what you
//! played, and for admins the accounts, library tasks and how to connect an assistant.

use super::auth::User;
use super::{AppError, Shared, auth, covers, events, gateway, guide, mcp, setup, users};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use minijinja::value::Serde;
use serde::Deserialize;

/// Plays shown here; the rest are on History.
const RECENT: usize = 8;

#[derive(Deserialize)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    headers: HeaderMap,
    Query(f): Query<Flash>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let guides = guide::waiting(&conn, &user)?;
    let (plays, _) = events::plays(&conn, user.id, "9999", RECENT)?;
    let mut ctx = minijinja::context! {
        section => "maintenance", user => Serde(&user), msg => f.msg, err => f.err,
        guides => Serde(&guides), plays => Serde(&plays),
    };
    if user.admin {
        let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
        let server = format!(
            "{}://{}",
            get("x-forwarded-proto").unwrap_or("http"),
            get(header::HOST.as_str()).unwrap_or("<server>:4410")
        );
        let tokens: Vec<_> = mcp::tokens(&conn)?
            .into_iter()
            .map(|t| serde_json::json!({ "user": t.user, "label": t.label, "last_used": t.last_used }))
            .collect();
        ctx = minijinja::context! {
            review => Serde(covers::counts(&conn)?), kinds => Serde(covers::kinds(&conn)?),
            search => Serde(covers::search_state(&conn)?),
            accounts => Serde(users::accounts(&app, &conn, &user)?),
            oidc => app.cfg.oidc.as_ref().map(|o| o.name.clone()),
            oidc_linked => conn.query_row("SELECT oidc IS NOT NULL FROM user WHERE id = ?", [user.id], |r| r.get::<_, bool>(0))?,
            connected => setup::connected_as(&app, &conn)?, gateway => app.cfg.gateway.clone(),
            addresses => gateway::addresses(&conn)?, here => auth::origin(&headers).ok(),
            server, tokens => Serde(&tokens), ..ctx
        };
    }
    Ok(app.render("maintenance.html", ctx)?.into_response())
}
