use crate::{
    access::Actor,
    content::{root, At},
    error::{Body, Error, Result},
    App,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use flow_core::*;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sqlx::{postgres::PgRow, types::Json as DbJson, PgConnection, Row};
use std::collections::BTreeSet;

pub async fn create(
    mut a: Actor,
    State(app): State<App>,
    Body(c): Body<CreateRepo>,
) -> Result<Json<Branch>> {
    a.admin()?;
    validate_name(&c.name).map_err(Error::bad)?;
    let mut tx = app.pool.begin().await?;
    sqlx::query("INSERT INTO repositories(repo) VALUES($1)")
        .bind(&c.name)
        .execute(&mut *tx)
        .await?;
    a.repo = c.name.clone();
    let head = record(
        &mut tx,
        &a,
        None,
        None,
        "Initialize repository",
        &Patch::new(),
        "",
    )
    .await?;
    sqlx::query("INSERT INTO branches(repo,name,head) VALUES($1,'main',$2)")
        .bind(c.name)
        .bind(&head)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(Branch {
        name: "main".into(),
        head,
    }))
}
pub async fn branches(a: Actor, State(app): State<App>) -> Result<Json<Vec<Branch>>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT name,head FROM branches WHERE repo=$1 ORDER BY name")
            .bind(&a.repo)
            .fetch_all(&app.pool)
            .await?;
    if rows.is_empty() {
        return Err(Error::missing("repository"));
    }
    Ok(Json(
        rows.into_iter()
            .map(|(name, head)| Branch { name, head })
            .collect(),
    ))
}
pub async fn branch(
    a: Actor,
    State(app): State<App>,
    Body(c): Body<CreateBranch>,
) -> Result<Json<Branch>> {
    a.admin()?;
    validate_name(&c.name).map_err(Error::bad)?;
    sqlx::query("INSERT INTO branches(repo,name,head) VALUES($1,$2,$3)")
        .bind(a.repo)
        .bind(&c.name)
        .bind(&c.at)
        .execute(&app.pool)
        .await?;
    Ok(Json(Branch {
        name: c.name,
        head: c.at,
    }))
}

fn from_row(row: PgRow) -> Workspace {
    Workspace {
        name: row.get("name"),
        owner: row.get("owner_name"),
        branch: row.get("branch"),
        base: row.get("base"),
        head: row.get("head"),
        paths: row.get("paths"),
    }
}
pub async fn workspaces(a: Actor, State(app): State<App>) -> Result<Json<Vec<Workspace>>> {
    let rows = sqlx::query("SELECT * FROM workspaces WHERE repo=$1 ORDER BY name")
        .bind(&a.repo)
        .fetch_all(&app.pool)
        .await?;
    Ok(Json(rows.into_iter().map(from_row).collect()))
}
pub async fn start(
    a: Actor,
    State(app): State<App>,
    Body(c): Body<CreateWorkspace>,
) -> Result<Json<Workspace>> {
    a.write()?;
    validate_name(&c.name).map_err(Error::bad)?;
    for p in &c.paths {
        validate_path(p).map_err(Error::bad)?;
    }
    let row = sqlx::query(
        "INSERT INTO workspaces(repo,name,owner_name,branch,base,head,paths,base_was_tip)
        SELECT repo,$2,$3,name,COALESCE($4,head),COALESCE($4,head),$5,COALESCE($4,head)=head
        FROM branches WHERE repo=$1 AND name=$6 RETURNING *",
    )
    .bind(a.repo)
    .bind(c.name)
    .bind(a.name)
    .bind(c.at)
    .bind(c.paths)
    .bind(c.branch)
    .fetch_one(&app.pool)
    .await?;
    Ok(Json(from_row(row)))
}
#[derive(Deserialize)]
pub struct WorkspaceQuery {
    #[serde(default)]
    write: bool,
}

#[derive(Serialize)]
pub struct WorkspaceAccess {
    #[serde(flatten)]
    workspace: Workspace,
    #[serde(skip_serializing_if = "Option::is_none")]
    writable: Option<bool>,
}

pub async fn workspace(
    a: Actor,
    State(app): State<App>,
    Path((_, name)): Path<(String, String)>,
    Query(q): Query<WorkspaceQuery>,
) -> Result<Json<WorkspaceAccess>> {
    let row = sqlx::query("SELECT * FROM workspaces WHERE repo=$1 AND name=$2")
        .bind(&a.repo)
        .bind(name)
        .fetch_one(&app.pool)
        .await?;
    let workspace = from_row(row);
    if q.write {
        // A preflight avoids uploading objects on behalf of a different
        // workspace owner. Mutations still recheck authority under lock.
        a.owner(&workspace)?;
    }
    Ok(Json(WorkspaceAccess {
        workspace,
        writable: q.write.then_some(true),
    }))
}
#[derive(Deserialize)]
pub struct Head {
    head: String,
}
pub async fn remove(
    a: Actor,
    State(app): State<App>,
    Path((_, name)): Path<(String, String)>,
    Query(q): Query<Head>,
) -> Result<Json<Workspace>> {
    let mut tx = app.pool.begin().await?;
    let w = lock_workspace(&mut tx, &a, &name, &q.head).await?;
    sqlx::query("DELETE FROM workspaces WHERE repo=$1 AND name=$2")
        .bind(a.repo)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(w))
}
pub async fn lock_workspace(
    db: &mut PgConnection,
    a: &Actor,
    name: &str,
    expected: &str,
) -> Result<Workspace> {
    let w = from_row(
        sqlx::query("SELECT * FROM workspaces WHERE repo=$1 AND name=$2 FOR UPDATE")
            .bind(&a.repo)
            .bind(name)
            .fetch_one(db)
            .await?,
    );
    a.owner(&w)?;
    if w.head != expected {
        return Err(Error::stale());
    }
    Ok(w)
}

fn commit(row: &PgRow) -> Commit {
    Commit {
        id: row.get("id"),
        parents: [
            row.get::<Option<String>, _>("first_parent"),
            row.get("second_parent"),
        ]
        .into_iter()
        .flatten()
        .collect(),
        author: row.get("author"),
        author_type: row.get("author_type"),
        message: row.get("message"),
        timestamp: row.get("stamp"),
    }
}
pub async fn history(
    a: Actor,
    State(app): State<App>,
    Query(q): Query<At>,
) -> Result<Json<Vec<Commit>>> {
    let limit = q.limit.unwrap_or(100);
    if !(1..=10000).contains(&limit) {
        return Err(Error::bad("Limit must be between 1 and 10000"));
    }
    if let Some(p) = &q.path {
        validate_path(p).map_err(Error::bad)?;
    }
    let mut db = app.pool.acquire().await?;
    // An unfiltered first-parent prefix is already in descending sequence
    // order. Stop at the requested limit. At an earlier merge the other
    // side may interleave, in which case the full DAG query is required.
    if q.path.is_none() {
        let rows = sqlx::query(
            "WITH RECURSIVE prefix(id,first_parent,second_parent,depth) AS (
               SELECT id,first_parent,second_parent,1 FROM revisions WHERE repo=$1 AND id=$2
               UNION ALL
               SELECT v.id,v.first_parent,v.second_parent,w.depth+1
               FROM prefix w CROSS JOIN LATERAL (
                 SELECT id,first_parent,second_parent FROM revisions
                 WHERE repo=$1 AND id=w.first_parent LIMIT 1
               ) v WHERE w.second_parent IS NULL AND w.depth<$3
             ) SELECT w.id,w.first_parent,w.second_parent,author,author_type,message,
                 to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') stamp
               FROM prefix w CROSS JOIN LATERAL (
                 SELECT author,author_type,message,created_at FROM revisions
                 WHERE repo=$1 AND id=w.id LIMIT 1
               ) v ORDER BY w.depth",
        )
        .bind(&a.repo)
        .bind(&q.at)
        .bind(limit)
        .fetch_all(&mut *db)
        .await?;
        let last = rows.last().ok_or_else(|| Error::missing("revision"))?;
        if rows.len() == limit as usize || last.get::<Option<String>, _>("second_parent").is_none()
        {
            return Ok(Json(rows.iter().map(commit).collect()));
        }
    } else {
        root(&mut db, &a.repo, &q.at).await?;
    }
    // Include both sides of a merge. Keep large patch values out of the recursive work table.
    let rows = sqlx::query(
        "WITH RECURSIVE walk(id) AS (
           VALUES ($2::text) UNION SELECT unnest(ARRAY[first_parent,second_parent])
           FROM walk w CROSS JOIN LATERAL (
             SELECT first_parent,second_parent FROM revisions
             WHERE repo=$1 AND id=w.id LIMIT 1
           ) v
         ) SELECT v.id,first_parent,second_parent,author,author_type,message,
             to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') stamp
           FROM walk w JOIN revisions v ON w.id=v.id
           WHERE v.repo=$1 AND ($3::text IS NULL OR patch ? $3) ORDER BY seq DESC LIMIT $4",
    )
    .bind(&a.repo)
    .bind(q.at)
    .bind(q.path)
    .bind(limit)
    .fetch_all(&mut *db)
    .await?;
    Ok(Json(rows.iter().map(commit).collect()))
}
pub async fn show(
    a: Actor,
    State(app): State<App>,
    Path((_, id)): Path<(String, String)>,
) -> Result<Json<Details>> {
    let row = sqlx::query(
        r#"SELECT r.*, to_char(r.created_at AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"') stamp,
                  c.local_id, c.workspace, c.owner_name, c.task, c.base
           FROM revisions r LEFT JOIN checkpoints c ON (r.repo, r.id) = (c.repo, c.revision)
           WHERE r.repo=$1 AND r.id=$2"#,
    )
    .bind(&a.repo)
    .bind(&id)
    .fetch_one(&app.pool)
    .await?;
    let checkpoint = row
        .get::<Option<String>, _>("local_id")
        .map(|local_id| Checkpoint {
            repo: a.repo,
            revision: id,
            local_id,
            workspace: row.get("workspace"),
            owner: row.get("owner_name"),
            author: row.get("author"),
            task: row.get("task"),
            base: row.get("base"),
        });
    Ok(Json(Details {
        commit: commit(&row),
        changes: row.get::<DbJson<Patch>, _>("patch").0,
        checkpoint,
    }))
}

// The unique key serializes only duplicates. In a rollback neither the receipt
// nor the changeset is visible. A racing replay waits for the original result.
pub async fn replay<R: DeserializeOwned>(
    db: &mut PgConnection,
    a: &Actor,
    key: &str,
    request: impl Serialize,
) -> Result<Option<R>> {
    a.write()?;
    if key.contains(char::from(0)) || key.trim().is_empty() || key.len() > 128 {
        return Err(Error::bad("Provide a retry key of 1–128 bytes"));
    }
    let hash = blake3::hash(&serde_json::to_vec(&request).map_err(Error::internal)?);
    // The receipt's immediate foreign key takes a KEY SHARE lock on
    // repositories, interlocking new writes with index reconstruction.
    let inserted = sqlx::query(
        "INSERT INTO receipts(repo,actor,request_key,fingerprint)
         VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
    )
    .bind(&a.repo)
    .bind(&a.name)
    .bind(key)
    .bind(hash.as_bytes().as_slice())
    .execute(&mut *db)
    .await?;
    if inserted.rows_affected() == 1 {
        return Ok(None);
    }
    let (prev, body): (Vec<u8>, DbJson<serde_json::Value>) = sqlx::query_as(
        "SELECT fingerprint,response FROM receipts WHERE repo=$1 AND actor=$2 AND request_key=$3",
    )
    .bind(&a.repo)
    .bind(&a.name)
    .bind(key)
    .fetch_one(db)
    .await?;
    if prev != hash.as_bytes() {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "key_reused",
            "Choose a new retry key for a different request",
        ));
    }
    Ok(Some(
        serde_json::from_value(body.0).map_err(Error::internal)?,
    ))
}
pub async fn finish<T: Serialize>(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    a: &Actor,
    key: &str,
    result: T,
) -> Result<Json<T>> {
    sqlx::query("UPDATE receipts SET response=$4 WHERE repo=$1 AND actor=$2 AND request_key=$3")
        .bind(&a.repo)
        .bind(&a.name)
        .bind(key)
        .bind(DbJson(&result))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(result))
}
pub async fn record(
    db: &mut PgConnection,
    a: &Actor,
    first: Option<&str>,
    second: Option<&str>,
    message: &str,
    patch: &Patch,
    tree: &str,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO revisions(repo,id,first_parent,second_parent,author,author_type,message,patch,root)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)").bind(&a.repo).bind(&id).bind(first).bind(second).bind(&a.name).bind(a.kind())
        .bind(message).bind(DbJson(patch)).bind(tree).execute(db).await?;
    Ok(id)
}
pub async fn move_workspace(
    db: &mut PgConnection,
    w: &mut Workspace,
    r: &str,
    id: String,
) -> Result<()> {
    sqlx::query("UPDATE workspaces SET head=$3 WHERE repo=$1 AND name=$2")
        .bind(r)
        .bind(&w.name)
        .bind(&id)
        .execute(db)
        .await?;
    w.head = id;
    Ok(())
}
pub async fn save(
    a: Actor,
    State(app): State<App>,
    Body(mut c): Body<Save>,
) -> Result<Json<Revision>> {
    let r = &a.repo;
    let mut tx = app.pool.begin().await?;
    if let Some(out) = replay(&mut tx, &a, &c.key, ("save", &c)).await? {
        return Ok(Json(out));
    }
    let mut w = lock_workspace(&mut tx, &a, &c.workspace, &c.expected_head).await?;
    if c.message.contains(char::from(0))
        || c.message.trim().is_empty()
        || c.message.len() > 16384
        || c.changes.is_empty()
    {
        return Err(Error::bad(
            "Supply a message (max 16 KiB) and at least one change",
        ));
    }
    if let Some(checkpoint) = &c.checkpoint {
        if !blake3::Hash::from_hex(&checkpoint.local_id)
            .is_ok_and(|id| id.to_hex().as_str() == checkpoint.local_id)
        {
            return Err(Error::bad(
                "Use a 64-digit lowercase hexadecimal local revision ID",
            ));
        }
        crate::coordination::validate_task(&checkpoint.task)?;
    }
    for path in c.changes.keys() {
        validate_path(path).map_err(Error::bad)?;
        if !w.paths.is_empty()
            && !w
                .paths
                .iter()
                .any(|p| path == p || path.strip_prefix(p).is_some_and(|s| s.starts_with('/')))
        {
            return Err(Error::bad(format!("{path} outside workspace paths")));
        }
    }
    let entries = c
        .changes
        .values()
        .flatten()
        .map(|value| FileEntry::decode(value).map_err(Error::bad))
        .collect::<Result<Vec<_>>>()?;
    let hashes = entries
        .iter()
        .map(|entry| &entry.hash)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM blobs WHERE repo=$1 AND hash=ANY($2)")
            .bind(r)
            .bind(&hashes)
            .fetch_one(&mut *tx)
            .await?;
    if count != hashes.len() as i64 {
        return Err(Error::bad(
            "Upload each referenced blob to this repository before saving",
        ));
    }
    let old = root(&mut tx, r, &w.head).await?;
    let tree = flow_storage::apply_save(&mut tx, r, &old, &mut c.changes).await?;
    if tree == old {
        return Err(Error::bad("No changes to save"));
    }
    crate::content::validate_links(&mut tx, &app, r, &old, &tree, &c.changes).await?;
    let id = record(
        &mut tx,
        &a,
        Some(&w.head),
        None,
        &c.message,
        &c.changes,
        &tree,
    )
    .await?;
    if let Some(checkpoint) = &c.checkpoint {
        // Commit identity, mapping, workspace move and receipt become visible together.
        sqlx::query(
            "INSERT INTO checkpoints(repo,revision,local_id,workspace,owner_name,task,base)
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(r)
        .bind(&id)
        .bind(&checkpoint.local_id)
        .bind(&w.name)
        .bind(a.human_owner())
        .bind(&checkpoint.task)
        .bind(&w.base)
        .execute(&mut *tx)
        .await?;
    }
    move_workspace(&mut tx, &mut w, r, id.clone()).await?;
    finish(tx, &a, &c.key, Revision { id }).await
}
