//! Reconcile two immutable heads. The destination is always the first parent.
use crate::{
    access::{read_policy, Actor},
    content::{self, root, Range},
    error::{Body, Error, Result},
    version::{finish, lock_workspace, move_workspace, record, replay},
    App,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use flow_core::*;
use sqlx::PgConnection;

// None denotes several maximal bases. Missing or unrelated heads are errors.
async fn ancestor(db: &mut PgConnection, r: &str, x: &str, y: &str) -> Result<Option<String>> {
    // A tip reachable from the other is the unique maximal base. Prove that
    // common case with bounded indexed lookups, even under the branch lock.
    // A miss proves nothing: fall through to the exact two-parent walk.
    // LATERAL LIMIT 1 keeps recursive probes on the (repo,id) key even
    // with stale statistics that underestimate the size of a new repository.
    let recent: Option<String> = sqlx::query_scalar(
        "WITH RECURSIVE recent(goal,id,first_parent,second_parent,depth) AS (
           SELECT CASE WHEN id=$2 THEN $3 ELSE $2 END,id,first_parent,second_parent,1
           FROM revisions WHERE repo=$1 AND id IN ($2,$3)
           UNION ALL
           SELECT w.goal,v.id,v.first_parent,v.second_parent,w.depth+1
           FROM recent w CROSS JOIN LATERAL (
             SELECT id,first_parent,second_parent FROM revisions
             WHERE repo=$1 AND id=w.first_parent LIMIT 1
           ) v
           WHERE w.depth<32
         ) SELECT goal FROM recent WHERE goal IN (id,first_parent,second_parent) LIMIT 1",
    )
    .bind(r)
    .bind(x)
    .bind(y)
    .fetch_optional(&mut *db)
    .await?;
    if recent.is_some() {
        return Ok(recent);
    }

    // A maximal common ancestor has no child in the common set. In a
    // criss-cross history no single one is safe to choose arbitrarily.
    let ids: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE walk(side,id) AS (
           SELECT side,id FROM (VALUES (1,$2::text),(2,$3::text)) seeds(side,id)
           JOIN revisions USING(id) WHERE repo=$1
           UNION
           SELECT w.side,unnest(ARRAY[v.first_parent,v.second_parent])
           FROM walk w CROSS JOIN LATERAL (
             SELECT first_parent,second_parent FROM revisions
             WHERE repo=$1 AND id=w.id LIMIT 1
           ) v
         ), common AS (
           SELECT id FROM walk WHERE id IS NOT NULL GROUP BY id HAVING count(*)=2
         ) SELECT id FROM common EXCEPT
           SELECT unnest(ARRAY[first_parent,second_parent]) FROM common c CROSS JOIN LATERAL (
             SELECT first_parent,second_parent FROM revisions
             WHERE repo=$1 AND id=c.id LIMIT 1
           ) v LIMIT 2",
    )
    .bind(r)
    .bind(x)
    .bind(y)
    .fetch_all(db)
    .await?;
    match ids.len() {
        0 => Err(Error::missing("common ancestor")),
        1 => Ok(ids.into_iter().next()),
        _ => Ok(None),
    }
}

fn ambiguous() -> Error {
    Error(StatusCode::CONFLICT, ErrorResponse::ambiguous_base())
}

pub async fn base(
    a: Actor,
    State(app): State<App>,
    Query(q): Query<Range>,
) -> Result<Json<Revision>> {
    let mut db = app.pool.acquire().await?;
    Ok(Json(Revision {
        id: ancestor(&mut db, &a.repo, &q.from, &q.to)
            .await?
            .ok_or_else(ambiguous)?,
    }))
}

async fn bytes(app: &App, r: &str, hash: &Option<String>) -> Result<Option<Vec<u8>>> {
    match hash {
        Some(h) => Ok(Some(app.store.get(r, h).await?)),
        None => Ok(None),
    }
}

async fn reconcile(
    db: &mut PgConnection,
    app: &App,
    r: &str,
    common: &str,
    mut incoming: Patch,
    current: Patch,
) -> Result<Patch> {
    let mut conflicts = path_collisions(&incoming, &current);
    for (path, theirs) in current {
        let Some(ours) = incoming.get(&path).cloned() else {
            continue;
        };
        if ours == theirs {
            incoming.remove(&path);
            continue;
        }
        let base = flow_storage::lookup(db, r, common, &path).await?;
        let result = merge_bytes(
            bytes(app, r, &base).await?.as_deref(),
            bytes(app, r, &ours).await?.as_deref(),
            bytes(app, r, &theirs).await?.as_deref(),
        );
        match result {
            Ok(Some(data)) => {
                let hash = content::put(db, app, r, data).await?;
                if Some(&hash) == theirs.as_ref() {
                    incoming.remove(&path);
                } else {
                    incoming.insert(path, Some(hash));
                }
            }
            Ok(None) => {
                incoming.insert(path, None);
            }
            Err(kind) => conflicts.push(Conflict {
                path,
                kind: kind.into(),
                base,
                ours,
                theirs,
            }),
        }
    }
    if !conflicts.is_empty() {
        let mut err = Error::new(
            StatusCode::CONFLICT,
            "conflict",
            "Resolve the conflicting paths against the current target before submitting.",
        );
        err.1.conflicts = conflicts;
        return Err(err);
    }
    Ok(incoming)
}

async fn combine(
    db: &mut PgConnection,
    app: &App,
    a: &Actor,
    dest: &str,
    source: &str,
    review: bool,
) -> Result<(String, Patch)> {
    let r = &a.repo;
    if dest == source {
        return Ok((dest.into(), Patch::new()));
    }
    let Some(base) = ancestor(db, r, dest, source).await? else {
        // Even when no single base can be chosen, identical tips can
        // converge without inferring any content change. Keep both parents.
        let tree = root(db, r, dest).await?;
        if root(db, r, source).await? != tree {
            return Err(ambiguous());
        }
        return join(db, a, dest, source, tree, Patch::new()).await;
    };
    if base == source {
        return Ok((dest.into(), Patch::new()));
    }
    // Fetch all three roots together. A direct child already carries the
    // exact delta against its first parent, including explicit deletions.
    let (common, from, to, direct): (String, String, String, Option<sqlx::types::Json<Patch>>) =
        sqlx::query_as(
            "SELECT b.root,s.root,d.root,CASE WHEN s.first_parent=b.id THEN s.patch END
             FROM revisions b
             JOIN revisions s ON s.repo=b.repo AND s.id=$3
             JOIN revisions d ON d.repo=b.repo AND d.id=$4
             WHERE b.repo=$1 AND b.id=$2",
        )
        .bind(r)
        .bind(&base)
        .bind(source)
        .bind(dest)
        .fetch_one(&mut *db)
        .await?;
    let incoming = match direct {
        Some(patch) => patch.0,
        None => flow_storage::diff(db, r, &common, &from).await?,
    };
    if base == dest && !review {
        return Ok((source.into(), incoming));
    }
    // Disjoint directories can be transplanted intact. Otherwise narrow
    // the destination diff to the paths that can affect this submission.
    let (tree, patch) =
        if let Some(tree) = flow_storage::splice(db, r, &common, &from, &to, &incoming).await? {
            (tree, incoming)
        } else {
            let current = flow_storage::intersecting_diff(db, r, &common, &to, &incoming).await?;
            let patch = reconcile(db, app, r, &common, incoming, current).await?;
            (flow_storage::apply(db, r, &to, &patch).await?, patch)
        };
    join(db, a, dest, source, tree, patch).await
}

async fn join(
    db: &mut PgConnection,
    a: &Actor,
    dest: &str,
    source: &str,
    tree: String,
    patch: Patch,
) -> Result<(String, Patch)> {
    let id = record(
        db,
        a,
        Some(dest),
        Some(source),
        &format!("Merge {source}"),
        &patch,
        &tree,
    )
    .await?;
    Ok((id, patch))
}
pub async fn sync(
    a: Actor,
    State(app): State<App>,
    Path((_, name)): Path<(String, String)>,
    Body(c): Body<SyncRequest>,
) -> Result<Json<Workspace>> {
    let mut tx = app.pool.begin().await?;
    if let Some(out) = replay(&mut tx, &a, &c.key, ("sync", &name, &c)).await? {
        return Ok(Json(out));
    }
    let mut w = lock_workspace(&mut tx, &a, &name, &c.expected_head).await?;
    let (id, _) = combine(&mut tx, &app, &a, &w.head, &c.at, false)
        .await
        .map_err(|mut e| {
            for conflict in &mut e.1.conflicts {
                std::mem::swap(&mut conflict.ours, &mut conflict.theirs);
            }
            e
        })?;
    move_workspace(&mut tx, &mut w, &a.repo, id).await?;
    finish(tx, &a, &c.key, w).await
}

async fn publish(
    db: &mut PgConnection,
    r: &str,
    target: &str,
    expected: &str,
    id: &str,
) -> Result<Outcome> {
    let update = sqlx::query("UPDATE branches SET head=$4 WHERE repo=$1 AND name=$2 AND head=$3")
        .bind(r)
        .bind(target)
        .bind(expected)
        .bind(id)
        .execute(db)
        .await?;
    if update.rows_affected() != 1 {
        return Err(Error::stale());
    }
    Ok(Outcome {
        status: "integrated".into(),
        head: id.into(),
        candidate: id.into(),
    })
}
fn check(p: &Policy, patch: &Patch) -> Result<()> {
    validate_policy(patch, &p.blocked_paths)
        .map_err(|msg| Error::new(StatusCode::UNPROCESSABLE_ENTITY, "validation_failed", msg))
}

pub async fn submit(
    a: Actor,
    State(app): State<App>,
    Body(c): Body<Submit>,
) -> Result<Json<Outcome>> {
    let mut tx = app.pool.begin().await?;
    if let Some(out) = replay(&mut tx, &a, &c.key, ("submit", &c)).await? {
        return Ok(Json(out));
    }
    let r = &a.repo;
    let w = lock_workspace(&mut tx, &a, &c.workspace, &c.expected_head).await?;
    // Queue integrations on one reference, without blocking reads, saves or other branches.
    let (dest, review, blocked_paths): (String, bool, Vec<String>) = sqlx::query_as(
        "SELECT b.head,r.review,r.blocked_paths FROM repositories r JOIN branches b USING(repo)
         WHERE r.repo=$1 AND b.name=$2 FOR SHARE OF r FOR NO KEY UPDATE OF b",
    )
    .bind(r)
    .bind(&c.target)
    .fetch_one(&mut *tx)
    .await?;
    let p = Policy {
        review,
        blocked_paths,
    };
    if c.expected_target.as_ref().is_some_and(|h| h != &dest) {
        return Err(Error::stale());
    }
    let (candidate, patch) = combine(&mut tx, &app, &a, &dest, &w.head, p.review).await?;
    check(&p, &patch)?;
    let outcome = if p.review && candidate != dest {
        sqlx::query(
            "INSERT INTO reviews(repo,candidate,target,expected,requester) VALUES($1,$2,$3,$4,$5)",
        )
        .bind(r)
        .bind(&candidate)
        .bind(c.target)
        .bind(&dest)
        .bind(&a.name)
        .execute(&mut *tx)
        .await?;
        Outcome {
            status: "pending_review".into(),
            head: dest,
            candidate,
        }
    } else {
        publish(&mut tx, r, &c.target, &dest, &candidate).await?
    };
    finish(tx, &a, &c.key, outcome).await
}

pub async fn approve(
    a: Actor,
    State(app): State<App>,
    Body(c): Body<Approve>,
) -> Result<Json<Outcome>> {
    a.admin()?;
    let r = &a.repo;
    let mut tx = app.pool.begin().await?;
    let p = read_policy(&mut tx, r).await?;
    let (target, expected, approved): (String, String, Option<String>) = sqlx::query_as(
        "SELECT target,expected,approved_by FROM reviews WHERE repo=$1 AND candidate=$2 FOR UPDATE",
    )
    .bind(r)
    .bind(&c.candidate)
    .fetch_one(&mut *tx)
    .await?;
    if approved.is_some() {
        return Ok(Json(Outcome {
            status: "integrated".into(),
            head: c.candidate.clone(),
            candidate: c.candidate,
        }));
    }
    let old = root(&mut tx, r, &expected).await?;
    let new = root(&mut tx, r, &c.candidate).await?;
    check(&p, &flow_storage::diff(&mut tx, r, &old, &new).await?)?;
    let out = publish(&mut tx, r, &target, &expected, &c.candidate).await?;
    sqlx::query("UPDATE reviews SET approved_by=$3 WHERE repo=$1 AND candidate=$2")
        .bind(r)
        .bind(c.candidate)
        .bind(a.name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(out))
}

pub async fn reviews(a: Actor, State(app): State<App>) -> Result<Json<Vec<Review>>> {
    let rows: Vec<(String, String, String, String, bool)> = sqlx::query_as(
        "SELECT q.candidate,q.target,q.expected,q.requester,b.head<>q.expected
       FROM reviews q JOIN branches b ON b.repo=q.repo AND b.name=q.target
       JOIN revisions v ON v.repo=q.repo AND v.id=q.candidate
       WHERE q.repo=$1 AND q.approved_by IS NULL ORDER BY v.seq DESC",
    )
    .bind(&a.repo)
    .fetch_all(&app.pool)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(candidate, target, expected, requester, stale)| Review {
                candidate,
                target,
                expected,
                requester,
                stale,
            })
            .collect(),
    ))
}
