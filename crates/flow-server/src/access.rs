use crate::{
    error::{Body, Error, Result},
    App,
};
use axum::{
    extract::{FromRequestParts, Path, State},
    http::{request::Parts, StatusCode},
    Json,
};
use flow_core::*;
use sqlx::PgConnection;
use std::collections::HashMap;

pub struct Actor {
    pub repo: String,
    pub name: String,
    role: String,
    actor_type: String,
}
impl Actor {
    pub fn write(&self) -> Result<()> {
        if self.role == "reader" {
            Err(Error::forbidden())
        } else {
            Ok(())
        }
    }
    pub fn admin(&self) -> Result<()> {
        if self.role != "admin" || self.actor_type != "human" {
            Err(Error::forbidden())
        } else {
            Ok(())
        }
    }
    pub fn owner(&self, w: &Workspace) -> Result<()> {
        self.write()?;
        if w.owner == self.name {
            Ok(())
        } else {
            self.admin()
        }
    }
    pub fn kind(&self) -> &str {
        &self.actor_type
    }
}

pub fn valid_token(s: &str) -> bool {
    (16..=512).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_graphic())
}
impl FromRequestParts<App> for Actor {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self> {
        let unauthorized = || {
            Error::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Supply a valid Flow bearer token",
            )
        };
        let token = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|s| valid_token(s))
            .ok_or_else(unauthorized)?;
        let digest = blake3::hash(token.as_bytes());
        let Path(mut params) = Path::<HashMap<String, String>>::from_request_parts(parts, app)
            .await
            .map_err(|_| Error::bad("Invalid URL path"))?;
        let repo = params.remove("repo").unwrap_or_default();
        if !repo.is_empty() {
            validate_name(&repo).map_err(Error::bad)?;
        }
        if app.admin == digest {
            return Ok(Actor {
                repo,
                name: "admin".into(),
                role: "admin".into(),
                actor_type: "human".into(),
            });
        }
        let (name, role, actor_type) = sqlx::query_as(
            "SELECT name,role,actor_type FROM members WHERE repo=$1 AND token_hash=$2",
        )
        .bind(&repo)
        .bind(digest.as_bytes().as_slice())
        .fetch_optional(&app.pool)
        .await?
        .ok_or_else(unauthorized)?;
        Ok(Actor {
            repo,
            name,
            role,
            actor_type,
        })
    }
}

pub async fn read_policy(db: &mut PgConnection, repo: &str) -> Result<Policy> {
    let (review, blocked_paths) =
        sqlx::query_as("SELECT review,blocked_paths FROM repositories WHERE repo=$1 FOR SHARE")
            .bind(repo)
            .fetch_one(db)
            .await?;
    Ok(Policy {
        review,
        blocked_paths,
    })
}
pub async fn policy(actor: Actor, State(app): State<App>) -> Result<Json<Policy>> {
    let mut db = app.pool.acquire().await?;
    Ok(Json(read_policy(&mut db, &actor.repo).await?))
}
pub async fn set_policy(
    actor: Actor,
    State(app): State<App>,
    Body(p): Body<Policy>,
) -> Result<Json<Policy>> {
    actor.admin()?;
    validate_policy(&Patch::new(), &p.blocked_paths).map_err(Error::bad)?;
    sqlx::query("UPDATE repositories SET review=$2,blocked_paths=$3 WHERE repo=$1 RETURNING repo")
        .bind(actor.repo)
        .bind(p.review)
        .bind(&p.blocked_paths)
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(p))
}

fn token_hash(app: &App, m: &Member) -> Result<Vec<u8>> {
    validate_name(&m.name).map_err(Error::bad)?;
    if m.name == "admin" || !matches!(m.role.as_str(), "reader" | "writer" | "admin") {
        return Err(Error::bad(
            "Use a non-reserved name and role reader, writer or admin",
        ));
    }
    let digest = blake3::hash(m.token.as_bytes());
    if !valid_token(&m.token) || digest == app.admin {
        return Err(Error::bad(
            "Supply a unique 16–512 character token using visible ASCII",
        ));
    }
    Ok(digest.as_bytes().to_vec())
}
pub async fn add_member(
    a: Actor,
    State(app): State<App>,
    Body(m): Body<Member>,
) -> Result<Json<Revision>> {
    a.admin()?;
    let hash = token_hash(&app, &m)?;
    let kind = m.actor_type.as_deref().unwrap_or("agent");
    if !matches!(kind, "human" | "agent") || (m.role == "admin" && kind != "human") {
        return Err(Error::bad(
            "Use actor_type human or agent. Only humans can administer a repository.",
        ));
    }
    sqlx::query("INSERT INTO members(repo,name,role,token_hash,actor_type) VALUES($1,$2,$3,$4,$5)")
        .bind(a.repo)
        .bind(&m.name)
        .bind(m.role)
        .bind(hash)
        .bind(kind)
        .execute(&app.pool)
        .await?;
    Ok(Json(Revision { id: m.name }))
}
pub async fn rotate(
    a: Actor,
    State(app): State<App>,
    Path((_, name)): Path<(String, String)>,
    Body(m): Body<Member>,
) -> Result<Json<Revision>> {
    a.admin()?;
    if name != m.name {
        return Err(Error::bad("Member name mismatch"));
    }
    let hash = token_hash(&app, &m)?;
    // Never let a rotation inherit an agent's workspaces and receipts as a human.
    let kind: String =
        sqlx::query_scalar("SELECT actor_type FROM members WHERE repo=$1 AND name=$2")
            .bind(&a.repo)
            .bind(&name)
            .fetch_one(&app.pool)
            .await?;
    if m.actor_type.as_ref().is_some_and(|new| new != &kind) {
        return Err(Error::bad("Actor type is permanent. Create a new member."));
    }
    if m.role == "admin" && kind != "human" {
        return Err(Error::bad("Only humans can administer a repository."));
    }
    sqlx::query(
        "UPDATE members SET role=$3,token_hash=$4 WHERE repo=$1 AND name=$2 RETURNING name",
    )
    .bind(a.repo)
    .bind(&name)
    .bind(m.role)
    .bind(hash)
    .fetch_one(&app.pool)
    .await?;
    Ok(Json(Revision { id: name }))
}
pub async fn revoke(
    a: Actor,
    State(app): State<App>,
    Path((_, name)): Path<(String, String)>,
) -> Result<Json<Revision>> {
    a.admin()?;
    // Reserve the name so a later registration cannot inherit the workspace or receipts.
    sqlx::query("UPDATE members SET token_hash=NULL WHERE repo=$1 AND name=$2 RETURNING name")
        .bind(a.repo)
        .bind(&name)
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(Revision { id: name }))
}
