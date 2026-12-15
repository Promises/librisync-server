//! Multi-user (fork): users, invite links and password-reset links. Admin only, except
//! `GET /users`, which every signed-in user may read (names for owner filters).

use axum::extract::{Path, State};
use axum::response::Response;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{no_content, OptionalJson};
use crate::auth::{Principal, Role};
use crate::error::{ApiError, ApiResult, JsonBody};
use crate::state::AppState;
use crate::users::{self, InviteView, Purpose, UserView};

fn require_admin(p: &Principal) -> ApiResult<()> {
    if p.is_admin() {
        Ok(())
    } else {
        Err(ApiError::forbidden("Only an administrator can manage users"))
    }
}

/// Members get names only: no roles, disabled flags or account counts of others.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicUser {
    id: i64,
    name: String,
}

pub async fn list(State(app): State<AppState>, Extension(principal): Extension<Principal>) -> ApiResult<Json<serde_json::Value>> {
    let all = users::list(&app.db).await?;
    if principal.is_admin() {
        return Ok(Json(serde_json::to_value(all).unwrap_or_default()));
    }
    let names: Vec<PublicUser> = all
        .into_iter()
        .filter(|u| !u.disabled)
        .map(|u| PublicUser { id: u.id, name: u.display_name.unwrap_or(u.username) })
        .collect();
    Ok(Json(serde_json::to_value(names).unwrap_or_default()))
}

async fn user_or_404(app: &AppState, id: i64) -> ApiResult<UserView> {
    users::get(&app.db, id).await?.ok_or_else(|| ApiError::not_found("No such user"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPatch {
    role: Option<Role>,
    disabled: Option<bool>,
    display_name: Option<String>,
}

pub async fn patch(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    JsonBody(p): JsonBody<UserPatch>,
) -> ApiResult<Json<UserView>> {
    require_admin(&principal)?;
    let user = user_or_404(&app, id).await?;
    let is_admin = user.role == "admin" && !user.disabled;
    let losing_admin = is_admin && (p.role == Some(Role::Member) || p.disabled == Some(true));
    if losing_admin && users::active_admins(&app.db).await? <= 1 {
        return Err(ApiError::conflict("This is the last administrator; make someone else an admin first"));
    }
    if p.disabled == Some(true) && principal.user_id() == Some(id) {
        return Err(ApiError::conflict("You can't disable yourself"));
    }
    if let Some(role) = p.role {
        sqlx::query("UPDATE users SET role = ? WHERE id = ?").bind(role.as_str()).bind(id).execute(&app.db).await?;
    }
    if p.display_name.is_some() {
        let name = users::clean_display_name(p.display_name.as_deref()).map_err(|m| ApiError::invalid_field("displayName", m))?;
        sqlx::query("UPDATE users SET display_name = ? WHERE id = ?").bind(name).bind(id).execute(&app.db).await?;
    }
    if let Some(disabled) = p.disabled {
        if disabled != user.disabled {
            users::set_disabled(&app, id, disabled).await?;
            tracing::info!("User {id} {}", if disabled { "disabled" } else { "enabled" });
        }
    }
    let view = user_or_404(&app, id).await?;
    app.hub.publish("user", &view);
    Ok(Json(view))
}

pub async fn delete(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    require_admin(&principal)?;
    let user = user_or_404(&app, id).await?;
    if principal.user_id() == Some(id) {
        return Err(ApiError::conflict("You can't delete yourself"));
    }
    if user.role == "admin" && !user.disabled && users::active_admins(&app.db).await? <= 1 {
        return Err(ApiError::conflict("This is the last administrator"));
    }
    // Their store accounts go to the admin doing this, so the pool keeps syncing.
    users::delete(&app, id, principal.user_id()).await?;
    tracing::info!("User {id} deleted");
    app.hub.publish("userRemoved", &json!({ "id": id }));
    Ok(no_content())
}

/// A freshly issued link: the token, once.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuedLink {
    token: String,
    /// `{externalUrl}/invite/{token}` when the server knows its address; else build it
    /// from the browser's address.
    url: Option<String>,
    #[serde(flatten)]
    link: InviteView,
}

fn issued(app: &AppState, token: String, link: InviteView) -> IssuedLink {
    let url = app.external_url().map(|base| format!("{}/invite/{token}", base.trim_end_matches('/')));
    IssuedLink { token, url, link }
}

pub async fn reset_link(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Json<IssuedLink>> {
    require_admin(&principal)?;
    let user = user_or_404(&app, id).await?;
    let (token, link) =
        users::create_link(&app.db, Purpose::Reset, Role::parse(&user.role), None, Some(id), principal.user_id()).await?;
    tracing::info!("Password reset link issued for user {id}");
    Ok(Json(issued(&app, token, link)))
}

pub async fn list_invites(State(app): State<AppState>, Extension(principal): Extension<Principal>) -> ApiResult<Json<Vec<InviteView>>> {
    require_admin(&principal)?;
    Ok(Json(users::list_open_links(&app.db).await?))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NewInvite {
    #[serde(default)]
    role: Option<Role>,
    #[serde(default)]
    display_name: Option<String>,
}

pub async fn create_invite(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    OptionalJson(b): OptionalJson<NewInvite>,
) -> ApiResult<Json<IssuedLink>> {
    require_admin(&principal)?;
    let name = users::clean_display_name(b.display_name.as_deref()).map_err(|m| ApiError::invalid_field("displayName", m))?;
    let role = b.role.unwrap_or(Role::Member);
    let (token, link) = users::create_link(&app.db, Purpose::Invite, role, name.as_deref(), None, principal.user_id()).await?;
    tracing::info!("Invite link issued ({}, valid until {})", role.as_str(), link.expires_at);
    Ok(Json(issued(&app, token, link)))
}

pub async fn revoke_invite(
    State(app): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    require_admin(&principal)?;
    if !users::revoke_link(&app.db, id).await? {
        return Err(ApiError::not_found("No such open link"));
    }
    Ok(no_content())
}
