//! Short-lived, advisory activity. Nothing here gates a save, sync or submit.

use crate::{
    access::Actor,
    error::{Body, Error, Result},
    App,
};
use axum::{
    extract::{Path, State},
    Json,
};
use flow_core::{validate_name, validate_path, Activity, Heartbeat, Overlap, Revision, Touch};
use sqlx::{postgres::PgRow, types::Json as DbJson, PgConnection, Row};
use std::collections::{BTreeMap, BTreeSet};

const MAX_PATH_BYTES_TOTAL: usize = 8 * 1024;
const MAX_OVERLAPS: usize = 16;

async fn owned_workspace(db: &mut PgConnection, a: &Actor, workspace: &str) -> Result<Vec<String>> {
    a.write()?;
    validate_name(workspace).map_err(Error::bad)?;
    let (owner, sparse): (String, Vec<String>) = sqlx::query_as(
        "SELECT owner_name,paths FROM workspaces WHERE repo=$1 AND name=$2 FOR SHARE",
    )
    .bind(&a.repo)
    .bind(workspace)
    .fetch_one(db)
    .await?;
    // Even administrators must not publish work on someone else's behalf.
    if owner != a.name {
        return Err(Error::forbidden());
    }
    Ok(sparse)
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(i, _)| &path[..i])
}

// Fixed-size keys keep even the longest accepted path within the GIN index
// entry limit. Hash collisions only widen the candidate set.
fn lookup_key(path: &str) -> i64 {
    i64::from_le_bytes(
        blake3::hash(path.as_bytes()).as_bytes()[..8]
            .try_into()
            .unwrap(),
    )
}

pub(crate) fn validate_task(task: &str) -> Result<()> {
    if task.trim().is_empty() || task.len() > 256 || task.chars().any(char::is_control) {
        return Err(Error::bad("Use a single-line task of 1–256 bytes"));
    }
    Ok(())
}

fn validate(input: &Heartbeat, sparse: &[String]) -> Result<i32> {
    let ttl = input.ttl_seconds.unwrap_or(30);
    if !(1..=300).contains(&ttl) {
        return Err(Error::bad("Use a lifetime between 1 and 300 seconds"));
    }
    validate_task(&input.task)?;
    if input.paths.len() > 128
        || input.paths.iter().map(|p| p.path.len()).sum::<usize>() > MAX_PATH_BYTES_TOTAL
    {
        return Err(Error::bad(
            "Use at most 128 paths and 8192 total path bytes",
        ));
    }
    let mut seen = BTreeSet::new();
    for touch in &input.paths {
        let path = touch.path.as_str();
        validate_path(path).map_err(Error::bad)?;
        if !seen.insert(path) {
            return Err(Error::bad("Supply each path only once"));
        }
        if !sparse.is_empty()
            && !sparse.iter().any(|root| {
                path == root
                    || path
                        .strip_prefix(root)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            })
        {
            return Err(Error::bad("Activity outside workspace paths"));
        }
        if touch
            .lines
            .is_some_and(|[start, end]| start == 0 || start > end)
        {
            return Err(Error::bad("Use one-based inclusive line ranges"));
        }
    }
    Ok(ttl as i32)
}

fn activity_row(row: PgRow) -> sqlx::Result<Activity> {
    Ok(Activity {
        actor: row.try_get("actor")?,
        owner: row.try_get("owner")?,
        workspace: row.try_get("workspace")?,
        task: row.try_get("task")?,
        branch: row.try_get("branch")?,
        base: row.try_get("base")?,
        head: row.try_get("head")?,
        paths: row.try_get::<DbJson<Vec<Touch>>, _>("paths")?.0,
        expires_at: row.try_get("valid_until")?,
        overlaps: vec![],
        truncated: false,
    })
}

type ByPath<'a> = BTreeMap<&'a str, Vec<(&'a Activity, &'a Touch)>>;

fn index(rows: &[Activity]) -> ByPath<'_> {
    let mut by_path = ByPath::new();
    for row in rows {
        for touch in &row.paths {
            by_path.entry(&touch.path).or_default().push((row, touch));
        }
    }
    by_path
}

fn hints(current: &Activity, by_path: &ByPath<'_>) -> (Vec<Overlap>, bool) {
    let mut hints = vec![];
    let mut bytes = 0;
    for touch in &current.paths {
        let path = touch.path.as_str();
        let exact_and_parents = std::iter::once(path)
            .chain(parents(path))
            .filter_map(|key| by_path.get(key));
        let prefix = format!("{path}/");
        let descendants = by_path
            .range(prefix.as_str()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(_, matches)| matches);
        for &(other, theirs) in exact_and_parents.chain(descendants).flatten() {
            if current.workspace == other.workspace || current.branch != other.branch {
                continue;
            }
            // Disjoint intervals are meaningful only in shared coordinates.
            if path == theirs.path && current.base == other.base {
                if let (Some([a, b]), Some([c, d])) = (touch.lines, theirs.lines) {
                    if b < c || d < a {
                        continue;
                    }
                }
            }
            bytes += path.len() + theirs.path.len();
            if hints.len() == MAX_OVERLAPS || bytes > MAX_PATH_BYTES_TOTAL {
                return (hints, true);
            }
            hints.push(Overlap {
                workspace: other.workspace.clone(),
                actor: other.actor.clone(),
                path: path.to_string(),
                other_path: theirs.path.clone(),
            });
        }
    }
    (hints, false)
}

pub async fn heartbeat(
    a: Actor,
    State(app): State<App>,
    Body(input): Body<Heartbeat>,
) -> Result<Json<Activity>> {
    let mut tx = app.pool.begin().await?;
    let sparse = owned_workspace(&mut tx, &a, &input.workspace).await?;
    let ttl = validate(&input, &sparse)?;
    let exact: Vec<_> = input.paths.iter().map(|p| lookup_key(&p.path)).collect();
    let ancestors: Vec<_> = input
        .paths
        .iter()
        .flat_map(|p| parents(&p.path))
        .map(lookup_key)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    sqlx::query(
        "INSERT INTO workspace_activity(repo,workspace,task,paths,exact_paths,parent_paths,expires_at)
         VALUES($1,$2,$3,$4,$5,$6,clock_timestamp()+$7::integer * interval '1 second')
         ON CONFLICT (repo,workspace) DO UPDATE SET task=excluded.task,paths=excluded.paths,
            exact_paths=excluded.exact_paths,parent_paths=excluded.parent_paths,
            expires_at=excluded.expires_at",
    )
    .bind(&a.repo)
    .bind(&input.workspace)
    .bind(input.task)
    .bind(DbJson(&input.paths))
    .bind(&exact)
    .bind(&ancestors)
    .bind(ttl)
    .execute(&mut *tx)
    .await?;

    // Resolve a small window of candidates before joining credentials and
    // decoding paths. A hot file may have thousands of active workspaces.
    let mut limit = Some((2 * MAX_OVERLAPS) as i64);
    let result = loop {
        let mut rows = sqlx::query(
            "WITH matches AS MATERIALIZED (
               SELECT workspace FROM workspace_activity
               WHERE repo=$1 AND workspace<>$2 AND expires_at > statement_timestamp()
                  AND (exact_paths && ($3::bigint[] || $4::bigint[]) OR parent_paths && $3)
               ORDER BY workspace LIMIT $5
             )
             SELECT actor,owner,workspace,task,branch,base,head,paths,
                    ceil(extract(epoch FROM expires_at))::bigint AS valid_until,
                    (SELECT count(*) FROM matches) AS matched
             FROM live_activity WHERE repo=$1 AND
                 (workspace=$2 OR workspace=ANY(ARRAY(SELECT workspace FROM matches)))
             ORDER BY workspace=$2, workspace",
        )
        .bind(&a.repo)
        .bind(&input.workspace)
        .bind(&exact)
        .bind(&ancestors)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let own = rows.pop().ok_or_else(Error::forbidden)?;
        let count: i64 = own.try_get("matched")?;
        let mut current = activity_row(own)?;
        if current.workspace != input.workspace || current.owner.as_deref() != a.human_owner() {
            return Err(Error::forbidden());
        }
        let peers = rows
            .into_iter()
            .map(activity_row)
            .collect::<sqlx::Result<Vec<_>>>()?;
        (current.overlaps, current.truncated) = hints(&current, &index(&peers));
        if current.truncated || limit != Some(count) {
            break current;
        }
        // Earlier workspaces may all be on other branches, use disjoint
        // line ranges, or have expired credentials. Check the remainder.
        limit = None;
    };
    tx.commit().await?;
    Ok(Json(result))
}

pub async fn activity(a: Actor, State(app): State<App>) -> Result<Json<Vec<Activity>>> {
    let mut rows = sqlx::query(
        "SELECT actor,owner,workspace,task,branch,base,head,paths,
                ceil(extract(epoch FROM expires_at))::bigint AS valid_until
         FROM live_activity WHERE repo=$1 ORDER BY workspace",
    )
    .bind(&a.repo)
    .try_map(activity_row)
    .fetch_all(&app.pool)
    .await?;
    let by_path = index(&rows);
    let overlaps: Vec<_> = rows.iter().map(|row| hints(row, &by_path)).collect();
    for (row, result) in rows.iter_mut().zip(overlaps) {
        (row.overlaps, row.truncated) = result;
    }
    Ok(Json(rows))
}

pub async fn clear(
    a: Actor,
    State(app): State<App>,
    Path((_, workspace)): Path<(String, String)>,
) -> Result<Json<Revision>> {
    let mut tx = app.pool.begin().await?;
    owned_workspace(&mut tx, &a, &workspace).await?;
    sqlx::query("DELETE FROM workspace_activity WHERE repo=$1 AND workspace=$2")
        .bind(&a.repo)
        .bind(&workspace)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(Revision { id: workspace }))
}
