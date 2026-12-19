use crate::{
    access::Actor,
    error::{Error, Result},
    App,
};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    Json,
};
use flow_core::*;
use serde::Deserialize;
use sqlx::{types::Json as DbJson, PgConnection, Row};
use std::collections::BTreeMap;

#[derive(Deserialize)]
pub struct At {
    pub at: String,
    pub path: Option<String>,
    pub limit: Option<i64>,
}
#[derive(Deserialize)]
pub struct Range {
    pub from: String,
    pub to: String,
}

pub async fn root(db: &mut PgConnection, r: &str, id: &str) -> Result<String> {
    Ok(
        sqlx::query_scalar("SELECT root FROM revisions WHERE repo=$1 AND id=$2")
            .bind(r)
            .bind(id)
            .fetch_one(db)
            .await?,
    )
}
pub async fn put(db: &mut PgConnection, app: &App, r: &str, bytes: Vec<u8>) -> Result<String> {
    let n = bytes.len() as i64;
    let hash = app.store.put(r, bytes).await?;
    let stored = app.store.compressed_size(r, &hash).await?;
    sqlx::query("INSERT INTO blobs (repo,hash,size,compressed_size) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
        .bind(r).bind(&hash).bind(n).bind(stored as i64).execute(db).await?;
    Ok(hash)
}
pub async fn upload(a: Actor, State(app): State<App>, bytes: Bytes) -> Result<Json<Blob>> {
    a.write()?;
    let mut db = app.pool.acquire().await?;
    sqlx::query("SELECT 1 FROM repositories WHERE repo=$1")
        .bind(&a.repo)
        .fetch_one(&mut *db)
        .await?;
    Ok(Json(Blob {
        hash: put(&mut db, &app, &a.repo, bytes.to_vec()).await?,
    }))
}
pub async fn download(
    a: Actor,
    State(app): State<App>,
    Path((_, hash)): Path<(String, String)>,
) -> Result<Bytes> {
    sqlx::query("SELECT 1 FROM blobs WHERE repo=$1 AND hash=$2")
        .bind(&a.repo)
        .bind(&hash)
        .fetch_one(&app.pool)
        .await?;
    Ok(app.store.get(&a.repo, &hash).await?.into())
}
pub async fn file(
    a: Actor,
    State(app): State<App>,
    Path((_, path)): Path<(String, String)>,
    Query(q): Query<At>,
) -> Result<Bytes> {
    validate_path(&path).map_err(Error::bad)?;
    let mut db = app.pool.acquire().await?;
    let h = root(&mut db, &a.repo, &q.at).await?;
    let hash = flow_storage::lookup(&mut db, &a.repo, &h, &path)
        .await?
        .ok_or_else(|| Error::missing("file"))?;
    let entry = FileEntry::decode(&hash).map_err(Error::internal)?;
    Ok(app.store.get(&a.repo, &entry.hash).await?.into())
}

// Revalidate the complete link graph when snapshots are combined. Two
// individually safe relative targets can escape the root when chained.
pub async fn validate_links(
    db: &mut PgConnection,
    app: &App,
    repo: &str,
    parent: &str,
    root: &str,
    patch: &Patch,
) -> Result<()> {
    let mut links = sqlx::query_scalar::<_, DbJson<BTreeMap<String, String>>>(
        "SELECT targets FROM flow_link_roots WHERE repo=$1 AND root=$2",
    )
    .bind(repo)
    .bind(parent)
    .fetch_optional(&mut *db)
    .await?
    .unwrap_or_default()
    .0;
    for (path, value) in patch {
        links.remove(path);
        if let Some(hash) = value.as_deref().and_then(|v| v.strip_prefix("120000:")) {
            let size: i64 = sqlx::query_scalar("SELECT size FROM blobs WHERE repo=$1 AND hash=$2")
                .bind(repo)
                .bind(hash)
                .fetch_one(&mut *db)
                .await?;
            if size > MAX_PATH_BYTES as i64 {
                return Err(Error::bad("Link target too long"));
            }
            let target = String::from_utf8(app.store.get(repo, hash).await?)
                .map_err(|_| Error::bad("Non-UTF-8 link target"))?;
            links.insert(path.clone(), target);
        }
    }
    if !links.is_empty() {
        check_link_graph(&links, |_| false, |_| false).map_err(Error::bad)?;
        sqlx::query("INSERT INTO flow_link_roots(repo,root,targets) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
            .bind(repo).bind(root).bind(DbJson(links)).execute(db).await?;
    }
    Ok(())
}
pub async fn tree(a: Actor, State(app): State<App>, Query(q): Query<At>) -> Result<Json<Tree>> {
    if let Some(p) = &q.path {
        validate_path(p).map_err(Error::bad)?;
    }
    let mut db = app.pool.acquire().await?;
    let h = root(&mut db, &a.repo, &q.at).await?;
    Ok(Json(
        flow_storage::tree(&mut db, &a.repo, &h, q.path.as_slice()).await?,
    ))
}
pub async fn diff(a: Actor, State(app): State<App>, Query(q): Query<Range>) -> Result<Json<Patch>> {
    let mut db = app.pool.acquire().await?;
    let from = root(&mut db, &a.repo, &q.from).await?;
    let to = root(&mut db, &a.repo, &q.to).await?;
    Ok(Json(
        flow_storage::diff(&mut db, &a.repo, &from, &to).await?,
    ))
}

pub async fn rebuild(a: Actor, State(app): State<App>) -> Result<Json<Revision>> {
    a.admin()?;
    let mut tx = app.pool.begin().await?;
    let r = &a.repo;
    // Mutations take a shared lock on the same row before deriving new roots.
    sqlx::query("SELECT repo FROM repositories WHERE repo=$1 FOR UPDATE")
        .bind(r)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM flow_trees WHERE repo=$1")
        .bind(r)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM flow_link_roots WHERE repo=$1")
        .bind(r)
        .execute(&mut *tx)
        .await?;
    let mut last = 0_i64;
    loop {
        let rows = sqlx::query(
            "SELECT v.seq,v.root,v.patch,COALESCE(p.root,'') AS parent FROM revisions v
            LEFT JOIN revisions p ON (p.repo,p.id)=(v.repo,v.first_parent)
            WHERE v.repo=$1 AND v.seq>$2 ORDER BY v.seq LIMIT 100",
        )
        .bind(r)
        .bind(last)
        .fetch_all(&mut *tx)
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            last = row.get("seq");
            let DbJson(patch): DbJson<Patch> = row.get("patch");
            let result = flow_storage::apply(&mut tx, r, row.get("parent"), &patch).await?;
            validate_links(&mut tx, &app, r, row.get("parent"), &result, &patch).await?;
            if result != row.get::<String, _>("root") {
                return Err(Error::internal(
                    "Rebuilt tree did not match stored revision",
                ));
            }
        }
    }
    let id = sqlx::query_scalar("SELECT head FROM branches WHERE repo=$1 AND name='main'")
        .bind(r)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(Revision { id }))
}
